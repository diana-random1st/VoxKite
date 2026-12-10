---
name: voxkite-meetings
description: Record, follow and summarize meetings on this Mac with VoxKite's offline meeting tools (meeting_start, live_tail, get_transcript, meeting_stop, summarize_meeting). Use when the user asks to record or transcribe a call, follow what is being said right now, find what was said or decided in a past meeting, or get its summary.
---

# VoxKite meetings

VoxKite records the microphone and the system audio of a call on this Mac and
transcribes both offline in realtime (Russian and English). Nothing leaves the
machine except the Markdown export, which goes to the user's Google Drive.

## Channels

- `me` is the microphone: the user.
- `others` is the system audio: everyone else on the call. There is no split
  between the other people; do not invent names for them.

## Record a meeting

1. `meeting_start` with a `title` and `language` (`ru` or `en`; use `auto`
   only when the language is unknown, it is less accurate). Only one meeting
   runs at a time.
2. `meeting_stop` when the user says the call is over. The summary and the
   Drive upload then run in the background.

Calls usually start by themselves: when a call app takes the microphone,
VoxKite starts a meeting titled from the calendar and stops it after the call.
Such a meeting has `auto_app` and `attendees`. Find it with `list_meetings`
(status `running`) before you start one. `meeting_cancel` deletes the running
meeting and its transcript; use it only when the user says the recording is
unwanted.

If `meeting_start` fails with a permission error, tell the user which
permission to grant (Microphone or System Audio Recording) to the app that
runs VoxKite. Do not retry in a loop.

## Follow a meeting while it runs

Poll `live_tail` with `after_seq` set to the `last_seq` of the previous call,
every few seconds. A word with `joins_prev: true` continues the previous word
on its channel: append it without a space. Do not re-read the whole transcript
on every poll.

## Read a past meeting

- `list_meetings` gives ids, titles, status and word counts, newest first.
- `get_transcript` pages whole words with `offset` and `limit`; follow
  `next_offset` until it is null. `meeting.summary` holds the summary once it
  exists.

## Summaries

A local LLM writes the summary after stop: overview, decisions, action items,
open questions, in the meeting language. If `meeting.summary` is still null a
minute or two after stop, the LLM was not running: call `summarize_meeting`.
It updates the export and replaces the copy on Drive.

Quote the transcript, not the summary, when the user asks what exactly was
said. Transcripts are raw speech recognition: a word can be misheard, so say
"according to the transcript" for anything that matters.
