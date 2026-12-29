# Provenance of borrowed code and models

Source: [fastrepl/anarlog](https://github.com/fastrepl/anarlog) at commit
`3c067c0`, MIT licence. Nothing was taken from `enterprise/`, which is under a
commercial licence.

| VoxKite file | Anarlog source | What was taken | Changes |
|---|---|---|---|
| `src/aec.rs` | `crates/aec/src/lib.rs`, `crates/aec/src/onnx/mod.rs`, `crates/aec/src/onnx/model.rs` | Two-stage DTLN-aec streaming loop: block sizes, FFT magnitude, mask, IFFT, overlap-add, model I/O names | Built on `ort` tensors instead of `anlg-onnx`/ndarray. Kept only the streaming path. Removed per-call output normalization, which rescaled each chunk on its own; output is clamped instead. Leftover samples are buffered between calls. |
| `models/model_128_1.onnx`, `models/model_128_2.onnx` | `crates/aec/data/models/` | DTLN-aec 128-unit models, unchanged. sha256 `a060e46a…7c082c` and `6b6e312f…f56705a` | None. Anarlog's tree does not record where the models came from. Their names and I/O shapes match DTLN-aec by N. Westhausen (MIT); this is assumed, not verified. |
| `src/capture.rs` (macOS system tap) | `crates/audio-actual/src/speaker/macos.rs` | Global mono process tap, private aggregate device, IO proc reading the first buffer | Samples go to an mpsc channel instead of a lock-free ring buffer (marked `s5d:debt`). F32 and I16 only. Devices are owned by one thread. |

MIT licence notice, from the Anarlog repository:

> Copyright (c) 2023-present Fastrepl, Inc.
>
> Permission is hereby granted, free of charge, to any person obtaining a copy
> of this software and associated documentation files (the "Software"), to deal
> in the Software without restriction, including without limitation the rights
> to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
> copies of the Software, and to permit persons to whom the Software is
> furnished to do so, subject to the following conditions: The above copyright
> notice and this permission notice shall be included in all copies or
> substantial portions of the Software.

The ASR sidecar (`sidecars/meeting-asr`) links TinyASR
(<https://github.com/dkaraush/tinyasr>, GPL-3.0-or-later, code and weights),
pinned to revision `39021c53`, and embeds its models `en-ru-uk`, `silero_vad` and
`tinylid`. The sidecar is GPL-3.0-or-later and has its own workspace; no crate of
this Apache-2.0 workspace links it.
The test fixtures in `tests/data` were generated with macOS `say` (voice Milena)
for this repository.
