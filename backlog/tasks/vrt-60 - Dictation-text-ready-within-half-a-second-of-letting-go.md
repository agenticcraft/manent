---
id: VRT-60
title: 'Dictation: text ready within half a second of letting go'
status: Done
assignee: []
created_date: '2026-12-11T09:56:00Z'
updated_date: '2026-12-11T11:41:00Z'
labels:
  - dictation
dependencies: []
priority: medium
ordinal: 64000
---

## Description

<!-- SECTION:DESCRIPTION:BEGIN -->
Dictation waits until the key is released and then transcribes everything, so the wait grows with the length (user, 2026-12-11: 22 s of speech took 4.9 s, 65 s took 13.5 s, plus up to 3 s of typing at 3 ms per character). Transcribe while the key is held, in pieces cut at pauses with the live-caption chunker (live.rs, VRT-16/VRT-32), so after release only the last piece remains; type faster. Also check why the engine runs at about 0.2 s per second of speech here (one ASR backend has 6 of 24 threads: set_concurrency(2, logical/4) in engine-helper/src/parakeet.rs). Ollama has no speech recognition, whisper.cpp on the iGPU is not expected to be faster and a GPU doesn't remove the wait that grows with length; the 110M model is English-only.
<!-- SECTION:DESCRIPTION:END -->

## Acceptance Criteria
<!-- AC:BEGIN -->
- [x] #1 Speech is transcribed in pieces while the key is held (cut at pauses, a word cut in two redone, as live captions); after release only the rest is transcribed
- [x] #2 Text is ready within ~0.5 s of letting go for short and long dictations (measured in the smoke test with Dutch and English speech, logged per dictation)
- [x] #3 Typing a long text (several hundred characters) takes well under a second and arrives complete and in order in a GTK field and a terminal
- [x] #4 Transcripts in pieces match the whole-recording transcript in quality on the NL and EN fixtures (keywords, no lost words at cuts)
- [x] #5 The engine thread budget for dictation is checked and the finding recorded
<!-- AC:END -->

## Implementation Plan

<!-- SECTION:PLAN:BEGIN -->
1. live.rs: extract the caption worker's chunk loop into a reusable ChunkedTranscriber (chunker + redo/extend logic, words in stream time); live::spawn uses it unchanged in behaviour.
2. dictation: the capture thread feeds 16 kHz audio over a channel to a worker thread with a ChunkedTranscriber on the EngineManager; on release the worker transcribes the rest (also a short one) and returns the words.
3. autopaste: type without a per-character pause; frames in batches with a flush, measured for completeness in GTK and alacritty.
4. Log per dictation: speech length, ms from release to text, typing ms.
5. Smoke: long NL dictation ready < ~0.5-1 s after release; long text typed complete. Check the engine thread budget (one backend = 6 threads of 24) and measure.
<!-- SECTION:PLAN:END -->

## Implementation Notes

<!-- SECTION:NOTES:BEGIN -->
Measured through the real engine (ignored test dictation::engine_tests; fixtures end in silence, so 'after release' is the rest only):
- Whole recording after release (before): NL 10.7 s -> 0.75 s, EN 6.0 s -> 0.40 s, EN 40.9 s -> 2.5 s.
- Pieces 2-6 s in 160 ms pauses: 0-0.17 s after release but WER NL 0.034 -> 0.103 ('wegens moord' cut into 'weg zmoord?', stray full stops).
- Pieces 3-12 s, cut only in pauses of >= 300 ms (chosen): WER NL 0.000, EN 0.000, two-speaker EN 0.016 (whole: 0.034 / 0.000 / 0.066); after release 0 ms when the speech ended with a pause, 0.45 s for a 6 s sentence without one. So the wait is the last sentence, not the whole dictation.
- Chunker got configurable bounds and pause length (Chunker::with_bounds); live captions keep 4-8 s / 160 ms. The caption worker's chunk loop is now live::ChunkedTranscriber, shared with dictation. Dictation pieces go through WAVs in XDG_RUNTIME_DIR (RAM), as before.
- Engine threads: one ASR backend has 6 of 24 logical threads (set_concurrency(2, logical/4)). With 12 threads (temporary override, reverted): NL 0.78 -> 0.64 s, EN 0.40 -> 0.35 s, 40.9 s 2.5 -> 2.3 s (10-18%). Not changed: small gain, and meetings would run two 12-thread backends on 12 cores. The user's slower real timings (22 s -> 4.9 s, about 0.2 s per s) vs 0.06 s per s here point at load or power state at the time, not the thread budget.
- Typing: batches of 32 characters per emulation sequence (one frame per press and release), 2 ms between batches, instead of a 3 ms pause per character.
- Smoke sandbox (spikes/dictation/out/sandbox) kept GNOME's old Ctrl+Shift+Space binding: run-isolated.sh got FRESH=1, and the smoke test holds the key the desktop bound.

Smoke (FRESH sandbox, all checks pass): NL 11.2 s of speech -> text 8 ms after release, EN 6.5 s (one sentence, no pause) -> 495 ms; 169 Dutch characters typed into alacritty in 38 ms, complete and in order; GTK, Russian layout paste and restart still pass. The default key is now Ctrl+Alt+Space (decided with the user: consistent with Ctrl+Alt+R/M; Ctrl+Shift+R/S would take browser reload and Save As from every app). Users who already bound the key keep it until they change it with 'Change keys…'.

Follow-up after the user's test of 0.1.9: the first dictation after the app started (engine not running) took 608 ms after release for 1.3 s of speech, and the first after 23 idle minutes 630 ms, against about 170 ms otherwise; the helper only started on the first request, at the release. Now warm_up() sends half a second of faint noise to the engine when the key goes down (the mic's audio waits in the channel): it starts the helper and warms it while the user speaks. Measured: cold start 392 ms after the press, warm 49-58 ms. Smoke: a short first dictation (2.5 s) ready 221 ms after release; all checks pass.
<!-- SECTION:NOTES:END -->

## Final Summary

<!-- SECTION:FINAL_SUMMARY:BEGIN -->
Dictation text is ready within about half a second of letting go, however long the dictation. The speech is transcribed in pieces while the key is held (live captions' chunker, now live::ChunkedTranscriber, with dictation bounds of 3-12 s cut only in pauses of at least 300 ms), so after the release only the last sentence is left: measured 0-0.5 s instead of 0.4-2.5 s (and 13.5 s for the user's 65 s dictation), with equal or better word error rate on the NL and EN fixtures. Typing goes in batches of 32 characters (169 characters in 38 ms). The engine thread budget was measured (6 of 24 threads per ASR backend; 12 threads gains 10-18%) and left as is. The default dictation key is now Ctrl+Alt+Space. Verified with the ignored real-engine test, unit tests, and smoke-dictation.py in a fresh GNOME sandbox. Risk: a long run-on sentence without a 300 ms pause is still transcribed after the release (up to 12 s of speech, about 1 s).
<!-- SECTION:FINAL_SUMMARY:END -->
