//! voxkite-meeting: record, list, show and sync meetings from the terminal.
//!
//!   voxkite-meeting record [--title T] [--language ru|en|auto]   Enter stops,
//!                                                    "cancel" + Enter deletes
//!   voxkite-meeting watch      record calls automatically (B10-B12)
//!   voxkite-meeting list
//!   voxkite-meeting show <meeting-id>
//!   voxkite-meeting summarize <meeting-id>
//!   voxkite-meeting sync
//!   voxkite-meeting mcp        MCP server on stdio (tools, panel, skill)

#[cfg(target_os = "macos")]
fn main() -> anyhow::Result<()> {
    use std::io::{BufRead, Write};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use anyhow::{bail, Context};
    use meeting_capture::{store::assemble, sync, MeetingService};

    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    if args.first().map(String::as_str) == Some("mcp") {
        // The service opens on the first tool call, not at startup.
        let stdin = std::io::stdin().lock();
        return meeting_capture::mcp_stdio::serve(stdin, Box::new(std::io::stdout()), MeetingService::open_default);
    }
    let svc = MeetingService::open_default()?;
    if args.first().map(String::as_str) == Some("watch") {
        // B14: record calls automatically; "cancel" + Enter deletes the
        // running meeting, Ctrl-C quits (a running meeting is recovered later).
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
        let svc = Arc::new(svc);
        meeting_capture::auto::spawn(svc.clone())?;
        eprintln!("watching for calls (language {}); type cancel + Enter to delete the running meeting", meeting_capture::auto::auto_language());
        for line in std::io::stdin().lock().lines() {
            if line?.trim() == "cancel" {
                match svc.cancel() {
                    Ok(id) => eprintln!("cancelled and deleted {id}"),
                    Err(e) => eprintln!("{e:#}"),
                }
            }
        }
        // No terminal (launchd, background): keep watching.
        loop {
            std::thread::park();
        }
    }
    match args.first().map(String::as_str) {
        Some("record") => {
            let title = flag("--title").unwrap_or_else(|| "Meeting".into());
            let language = flag("--language").unwrap_or_else(|| "ru".into());
            let m = svc.start(&title, &language)?;
            eprintln!("recording {} ({}), press Enter to stop", m.id, m.language);
            // Print words live, as an agent would see them via live_tail.
            let done = Arc::new(AtomicBool::new(false));
            let printer = {
                let (store, id, done) = (svc.store().clone(), m.id.clone(), done.clone());
                std::thread::spawn(move || {
                    let mut seq = 0;
                    while !done.load(Ordering::Acquire) {
                        if let Ok(pieces) = store.tail(&id, seq, 1000) {
                            if let Some(last) = pieces.last() {
                                seq = last.seq;
                            }
                            let mut out = std::io::stdout().lock();
                            for w in assemble(&pieces) {
                                let sep = if w.joins_prev { "" } else { " " };
                                let _ = write!(out, "{sep}{}", w.text);
                            }
                            let _ = out.flush();
                        }
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                })
            };
            let mut line = String::new();
            let _ = std::io::stdin().lock().read_line(&mut line);
            if line.trim() == "cancel" {
                done.store(true, Ordering::Release);
                let _ = printer.join();
                eprintln!("\ncancelled and deleted {}", svc.cancel()?);
                return Ok(());
            }
            let m = svc.stop()?;
            done.store(true, Ordering::Release);
            let _ = printer.join();
            println!();
            eprintln!("saved {} words; export: {}", m.word_count, m.export_path.unwrap_or_default());
            eprintln!("summarizing with the local LLM, then uploading to Drive...");
            svc.wait_finalized();
            let m = svc.store().get(&m.id)?.context("meeting vanished")?;
            eprintln!(
                "summary: {}; Drive: {}",
                if m.summary.is_some() { "written" } else { "none (LLM not reachable?)" },
                if m.synced_at.is_some() { "uploaded" } else { "pending, `voxkite-meeting sync` retries it" }
            );
        }
        Some("list") => {
            for m in svc.store().list(50)? {
                println!("{}  {}  {:<11} {:>6} words  {}", m.id, m.started_at, m.status, m.word_count, m.title);
            }
        }
        Some("show") => {
            let id = args.get(1).context("usage: voxkite-meeting show <meeting-id>")?;
            let m = svc.store().get(id)?.with_context(|| format!("unknown meeting {id}"))?;
            let words = svc.store().words(id, 0, usize::MAX >> 1)?;
            print!("{}", meeting_capture::export::render(&m, &words));
        }
        Some("summarize") => {
            let id = args.get(1).context("usage: voxkite-meeting summarize <meeting-id>")?;
            let m = svc.summarize(id)?;
            println!("{}", m.summary.unwrap_or_default());
            svc.wait_finalized(); // a copy on Drive is replaced before exit
        }
        Some("sync") => {
            // Exports interrupted meetings first; its own upload pass runs too.
            svc.recover_in_background();
            svc.wait_finalized();
            let n = sync::sync_pending(svc.store(), &sync::GwsDrive::from_env());
            let left = svc.store().pending_sync()?.len();
            println!("uploaded {n}, still pending {left}");
        }
        _ => bail!("usage: voxkite-meeting record [--title T] [--language ru|en|auto] | watch | list | show <id> | summarize <id> | sync | mcp"),
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("voxkite-meeting needs macOS (CoreAudio process tap)");
    std::process::exit(1);
}
