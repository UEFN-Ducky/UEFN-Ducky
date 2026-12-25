# Third-Party Notices

UEFN-Ducky is licensed under the Ducky Source-Available License v1.0 (see
[LICENSE](LICENSE)). It bundles or depends on the third-party components below, each
under its own license. This file also documents Epic Games components that are
**not** redistributed but are loaded at runtime from the user's own installation.

---

## Epic Games / UEFN affiliation

This project is not affiliated with, endorsed by, or sponsored by Epic Games, Inc.
"Unreal", "Unreal Engine", "UEFN", "Verse", and "Fortnite" are trademarks or
registered trademarks of Epic Games, Inc. Use of Unreal Editor for Fortnite (UEFN)
and its bundled tooling is governed by Epic's own license terms.

---

## Not redistributed — sourced from the user's UEFN install

UEFN-Ducky ships **no** Epic Games proprietary assets. The following are read at first
launch from the user's local Unreal Editor for Fortnite (UEFN) installation
(`…\Epic Games\Fortnite\VSCode\`) and cached into git-ignored paths:

- **Verse language support** (`Verse.vsix`) — grammar, snippets, themes, and the Verse
  language server (`verse-lsp` / `uLangServer`).
- **Unreal Revision Control** (`URC.vsix`) — the URC VS Code extension assets.

These are governed by the **Unreal® Engine End User License Agreement**
(https://www.unrealengine.com/eula), which the user accepts when installing UEFN.
UEFN-Ducky only automates local workflows against tooling the user already has; it is
not affiliated with or endorsed by Epic Games, Inc.

---

## Optional offline dictation

Desktop offline dictation links **transcribe.cpp** (`transcribe-cpp` / `ggml`, MIT license)
into `Ducky-Backend` and downloads **Parakeet Ultra** by Moondream
(https://huggingface.co/moondream/parakeet-ultra, **CC-BY-4.0**,
https://creativecommons.org/licenses/by/4.0/legalcode) in the Q4_K_M GGUF quantization
published by handy-computer (https://huggingface.co/handy-computer/parakeet-ultra-gguf) on
first use.
[transcribe.cpp](https://github.com/handy-computer/transcribe.cpp/blob/v0.6.0/LICENSE) · [Parakeet Ultra (CC-BY-4.0)](https://huggingface.co/moondream/parakeet-ultra)

## Downloaded on first use — sandbox tools

A sandbox gets these pinned tools when it first asks for them; each entry names the systems it
is pinned for. Each download is checked against its SHA-256 before it is unpacked or run, and
lands under `%LOCALAPPDATA%\UEFN-Ducky\tools\sandbox\`.

### Node.js
- **Version:** 24.21.0 (`node-v24.21.0-win-x64.zip`; Windows x64)
- **License:** MIT (Node's `LICENSE`); the same `LICENSE` file in the download lists the
  licences of the parts Node bundles
- **Source:** https://nodejs.org · https://github.com/nodejs/node/tree/v24.21.0
- Downloaded on first use; not part of the installer.

### uv
- **Version:** 0.12.23 (`uv-x86_64-pc-windows-msvc.zip`; Windows x64)
- **License:** MIT OR Apache-2.0 (uv's `Cargo.toml` and `README`)
- **Source:** https://github.com/astral-sh/uv/tree/0.12.23
- Downloaded on first use; not part of the installer.

### Python (installed by uv for sandboxes)
- **Version:** CPython 3.12 (`uv python install 3.12`: the newest 3.12 release uv knows;
  Windows x64, through the uv above)
- **License:** PSF-2.0 (CPython's `LICENSE`); the install carries the licence files of the
  libraries it bundles. This is not the app's own Python listed under Bundled dependencies.
- **Source:** https://www.python.org · builds from https://github.com/astral-sh/python-build-standalone
- Downloaded on first use; not part of the installer.

### MinGit (Git for Windows)
- **Version:** 2.56.0.2 (`MinGit-2.56.0.2-64-bit.zip`; Windows x64)
- **License:** GPL-2.0-only (Git's `COPYING`); the archive carries the licences of the
  components it bundles
- **Source:** https://github.com/git-for-windows/git/releases/tag/v2.56.0.windows.2
- Downloaded on first use; not part of the installer.

### rustup and the Rust toolchain (walled Windows sandboxes; Windows x64)
- **Version:** rustup-init 1.29.3 (x86_64-pc-windows-gnu), installing the
  `stable-x86_64-pc-windows-gnu` toolchain
- **License:** MIT OR Apache-2.0 (rustup's `Cargo.toml`, Rust's `COPYRIGHT`); the toolchain's
  third-party parts are listed in the `COPYRIGHT.html` shipped with it
- **Source:** https://github.com/rust-lang/rustup · https://github.com/rust-lang/rust ·
  https://static.rust-lang.org/rustup/archive/1.29.3/x86_64-pc-windows-gnu/rustup-init.exe
- Downloaded on first use; not part of the installer.

## Bundled dependencies

### FFmpeg
- **License:** LGPL-2.1-or-later (BtbN `win64-lgpl-shared` build; no GPL components)
- **Shipped as:** `tools/ffmpeg/` inside the app (`ffmpeg.exe`, `ffprobe.exe`, shared DLLs) together
  with the archive's `LICENSE.txt`. Verified by SHA-256 at build time. The DLLs sit beside the
  executables and can be replaced with your own build of the same FFmpeg version.
- **Use:** run only as a separate process to extract frames and audio from chat videos; UEFN-Ducky
  does not link against it. Source: https://ffmpeg.org and the BtbN release
  `autobuild-2026-08-31-13-27` (https://github.com/BtbN/FFmpeg-Builds). Running from source
  (not packaged) downloads the same pinned build into `%LOCALAPPDATA%\UEFN-Ducky\tools\ffmpeg\`.

### Ad and tracker lists of the Browser: EasyList, EasyPrivacy, AdAway
- **EasyList** and **EasyPrivacy** — © The EasyList authors (https://easylist.to/), used under
  **CC BY-SA 3.0** (https://creativecommons.org/licenses/by-sa/3.0/).
- **AdAway default blocklist** — © Kicelo, Dominik Schuermann and contributors
  (https://github.com/AdAway/adaway.github.io/), **CC BY 3.0**
  (https://creativecommons.org/licenses/by/3.0/).
- **Changed:** merged with Ducky's own lists and written as rules and styles of the browser itself,
  without the lines those can't express (the files in `native_launcher/app/src/browser_shield/`).
  Those files are an adaptation and are themselves available under CC BY-SA 3.0; the rest of Ducky
  is not affected. Versions, dates and how they are made: `build/browser_shield/LICENSES.txt`.

### Skill and tool search: potion-base-8M, NumPy, Hugging Face Tokenizers
- **potion-base-8M** (MinishLab, https://huggingface.co/minishlab/potion-base-8M) — **License:** MIT.
  A model2vec static embedding distilled from BAAI `bge-base-en-v1.5` (MIT). Shipped as
  `models/search/` inside the app (the embedding matrix as float16, the tokenizer, the config and
  the upstream model card), fetched at build time at a pinned commit and checked by SHA-256
  (`build/fetch_search_model.py`). Used only to rank skills and tools by meaning; nothing is
  downloaded at runtime.
- **NumPy** — **License:** BSD-3-Clause (© NumPy Developers); its Windows wheel bundles
  **OpenBLAS** (BSD-3-Clause). https://numpy.org
- **Tokenizers** (Hugging Face) — **License:** Apache-2.0. https://github.com/huggingface/tokenizers

### @lore-vcs/sdk
- **License:** MIT
- **Copyright:** © 2026 Epic Games, Inc.
- **Used by:** `ducky_app/frontend/ui_web/urc_sidecar` (Unreal Revision Control integration)
- Vendored under `ducky_app/frontend/ui_web/urc_sidecar/vendor/lore-vcs-sdk/`. The MIT license
  text is retained in that directory's `LICENSE` file.

### Monaco Editor
- **License:** MIT (© Microsoft Corporation)
- Used by the control-panel web UI for the Verse editor.

### Python runtime and standard library
- **License:** PSF License — https://docs.python.org/3/license.html

### PyInstaller
- **License:** GPL with a bootloader exception permitting distribution of frozen apps
- https://pyinstaller.org

### mxc-sdk (sandbox walls) and the other Rust crates
- **mxc-sdk 1.2.0** — Microsoft's sandbox SDK, compiled into Ducky-Backend and
  `sandbox-exec`, with Ducky's three patches (`native_launcher/vendor/mxc-sdk/PATCH.md`).
  **License:** MIT, Copyright (c) Microsoft Corporation (its `Cargo.toml` and every
  source file's header; the published package has no separate licence file).
  Source: https://github.com/microsoft/mxc
- Every Rust crate in the launcher, the backend and `sandbox-exec` is listed with its
  licence text in `THIRD_PARTY_RUST.txt` beside the app (written at build time by
  `build/rust_notices.py` from `cargo metadata`).

### Python and Node dependencies
- Runtime Python wheels are listed in `requirements.txt`; each is under its own
  license. Generate an exact inventory with `pip-licenses`.
- Node dependencies are listed in the respective `package.json` files; each is under its
  own license.

---

## Epic / UEFN trademark notice

"Unreal", "Unreal Engine", "UEFN", "Verse", and "Fortnite" are trademarks or registered
trademarks of Epic Games, Inc. End users need Unreal Editor for Fortnite (UEFN) under
Epic's terms. You are responsible for compliance with Epic's UEFN, Fortnite Creator, and
EULA terms when distributing software that targets UEFN.
