// @s5d:component comp.headset-dictation
//! The macOS side of a dictation: permissions, microphone, clipboard, sounds.

use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use log::warn;
use meeting_capture::capture::{self, Mic};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{
    NSPasteboard, NSPasteboardContentsOptions, NSPasteboardItem, NSPasteboardTypeString, NSPasteboardWriting,
};
use objc2_core_graphics::{CGEvent, CGEventFlags, CGEventSource, CGEventSourceStateID, CGEventTapLocation};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString};

use super::speech::Detector;
use super::{Host, Signal};
use crate::config::Config;
use crate::voice::stt::{MicClaim, SttManager};
use crate::voice::tts::TtsManager;
use crate::voice::vad::SileroVadEngine;

const KEY_V: u16 = 9;
/// How long the active app gets to read the clipboard after Cmd+V.
const PASTE_TIME: Duration = Duration::from_secs(1);
/// Clipboard managers skip an item of this type (nspasteboard.org).
const TRANSIENT: &str = "org.nspasteboard.TransientType";

pub struct MacHost {
    stt: Arc<SttManager>,
    tts: Arc<TtsManager>,
    runtime: tokio::runtime::Handle,
}

impl MacHost {
    /// Call it on the async runtime.
    pub fn new(stt: Arc<SttManager>, tts: Arc<TtsManager>) -> Self {
        Self { stt, tts, runtime: tokio::runtime::Handle::current() }
    }
}

impl Host for MacHost {
    fn check_ready(&self) -> Result<()> {
        self.stt.check_model()?;
        capture::request_mic_permission()?;
        ensure!(
            may_press_keys(),
            "Accessibility permission is missing: allow VoxKite in System Settings > Privacy & Security > Accessibility"
        );
        Ok(())
    }

    fn claim_mic(&self) -> Option<MicClaim> {
        self.stt.claim_mic()
    }

    fn open_mic(&self) -> Result<Mic> {
        // VoxKite's own voice would be dictated too.
        self.tts.interrupt();
        capture::open_default_mic()
    }

    fn detector(&self) -> Result<Detector> {
        let mut engine = SileroVadEngine::new()?;
        Ok(Box::new(move |frame| Ok(engine.is_speech(frame)?.1)))
    }

    fn transcribe(&self, samples: Vec<f32>) -> Result<String> {
        self.runtime.block_on(self.stt.transcribe_speech(&samples, &Config::load().language))
    }

    fn paste(&self, text: &str) -> Result<()> {
        // One at a time: a second paste would save the text of the first as
        // the clipboard of the user.
        static PASTING: Mutex<()> = Mutex::new(());
        let _one = PASTING.lock().unwrap_or_else(|e| e.into_inner());
        paste_with(&NSPasteboard::generalPasteboard(), text, || {
            press_cmd_v()?;
            std::thread::sleep(PASTE_TIME);
            Ok(())
        })
    }

    fn signal(&self, signal: Signal) {
        match signal {
            Signal::Listening => run("/usr/bin/afplay", &["/System/Library/Sounds/Tink.aiff"]),
            Signal::Failed(why) => alert(&why),
        }
    }
}

/// An error sound and a notification.
pub fn alert(text: &str) {
    run("/usr/bin/afplay", &["/System/Library/Sounds/Basso.aiff"]);
    // The text is an argument, not a part of the script.
    let script = "on run argv\ndisplay notification (item 1 of argv) with title \"VoxKite\"\nend run";
    run("/usr/bin/osascript", &["-e", script, text]);
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    /// `options` is a CFDictionary, which an NSDictionary is too.
    fn AXIsProcessTrustedWithOptions(options: &NSDictionary<NSString, NSNumber>) -> u8;
}

/// The Accessibility permission; macOS shows its prompt when it is missing.
/// Not `CGPreflightPostEventAccess`: that one keeps the answer it gave first,
/// so a permission given while VoxKite runs would need a restart.
fn may_press_keys() -> bool {
    let prompt = NSString::from_str("AXTrustedCheckOptionPrompt");
    let options = NSDictionary::from_slices(&[&*prompt], &[&*NSNumber::new_bool(true)]);
    // SAFETY: the signature is the one in AXUIElement.h; the call only reads `options`.
    unsafe { AXIsProcessTrustedWithOptions(&options) != 0 }
}

/// Start a helper and do not wait for it.
fn run(program: &str, args: &[&str]) {
    let child = Command::new(program).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    match child {
        // Waited for on its own thread, so that no zombie stays.
        Ok(mut child) => drop(std::thread::spawn(move || child.wait())),
        Err(e) => warn!("dictation: {program}: {e}"),
    }
}

fn press_cmd_v() -> Result<()> {
    let source = CGEventSource::new(CGEventSourceStateID::CombinedSessionState);
    for down in [true, false] {
        let event = CGEvent::new_keyboard_event(source.as_deref(), KEY_V, down).context("cannot make a key press")?;
        CGEvent::set_flags(Some(&event), CGEventFlags::MaskCommand);
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
    }
    Ok(())
}

/// Put `text` on the clipboard, let `press` paste it, and put back what was
/// there, in every type it had.
fn paste_with(board: &NSPasteboard, text: &str, press: impl FnOnce() -> Result<()>) -> Result<()> {
    let saved = copy_items(board);
    let item = NSPasteboardItem::new();
    // SAFETY: an immutable constant of AppKit.
    item.setString_forType(&NSString::from_str(text), unsafe { NSPasteboardTypeString });
    item.setString_forType(&NSString::new(), &NSString::from_str(TRANSIENT));
    // Not offered to other devices by Universal Clipboard.
    board.prepareForNewContentsWithOptions(NSPasteboardContentsOptions::CurrentHostOnly);
    ensure!(write(board, vec![item]), "cannot write to the clipboard");
    let ours = board.changeCount();

    let pressed = press();
    // Somebody copied something meanwhile: that stays.
    if board.changeCount() == ours {
        board.clearContents();
        if !saved.is_empty() && !write(board, saved) {
            warn!("dictation: cannot put the clipboard back");
        }
    }
    pressed
}

fn write(board: &NSPasteboard, items: Vec<Retained<NSPasteboardItem>>) -> bool {
    let items: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> =
        items.into_iter().map(ProtocolObject::from_retained).collect();
    board.writeObjects(&NSArray::from_retained_slice(&items))
}

/// Items of a clipboard cannot be written again, so their data is copied.
fn copy_items(board: &NSPasteboard) -> Vec<Retained<NSPasteboardItem>> {
    let Some(items) = board.pasteboardItems() else { return Vec::new() };
    items
        .iter()
        .map(|item| {
            let copy = NSPasteboardItem::new();
            for kind in item.types().iter() {
                if let Some(data) = item.dataForType(&kind) {
                    copy.setData_forType(&data, &kind);
                }
            }
            copy
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AppKit crashes when several threads use clipboards at once, even
    /// different ones, so these tests take turns, as `paste` does.
    static APPKIT: Mutex<()> = Mutex::new(());

    fn text(board: &NSPasteboard) -> Option<String> {
        board.stringForType(unsafe { NSPasteboardTypeString }).map(|s| s.to_string())
    }

    fn board_with(content: &str) -> Retained<NSPasteboard> {
        // Its own clipboard: the one of the user is not touched.
        let board = NSPasteboard::pasteboardWithUniqueName();
        board.clearContents();
        board.setString_forType(&NSString::from_str(content), unsafe { NSPasteboardTypeString });
        board
    }

    #[test]
    fn s5d_ac_uc_headset_dictation_clipboard() {
        let _turn = APPKIT.lock().unwrap_or_else(|e| e.into_inner());
        let board = board_with("before");
        let mut pasted = None;
        paste_with(&board, "dictated", || {
            pasted = text(&board);
            Ok(())
        })
        .unwrap();
        assert_eq!(pasted.as_deref(), Some("dictated"));
        assert_eq!(text(&board).as_deref(), Some("before"));
    }

    #[test]
    fn a_copy_made_meanwhile_stays() {
        let _turn = APPKIT.lock().unwrap_or_else(|e| e.into_inner());
        let board = board_with("before");
        paste_with(&board, "dictated", || {
            board.clearContents();
            board.setString_forType(&NSString::from_str("newer"), unsafe { NSPasteboardTypeString });
            Ok(())
        })
        .unwrap();
        assert_eq!(text(&board).as_deref(), Some("newer"));
    }

    #[test]
    fn the_clipboard_is_put_back_when_the_paste_fails() {
        let _turn = APPKIT.lock().unwrap_or_else(|e| e.into_inner());
        let board = board_with("before");
        assert!(paste_with(&board, "dictated", || anyhow::bail!("no key press")).is_err());
        assert_eq!(text(&board).as_deref(), Some("before"));
    }
}
