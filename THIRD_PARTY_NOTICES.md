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

Offline dictation on Windows uses one of two engines, picked by language. Nothing is
downloaded before the person asks for it.

### Whisper
- The first installation downloads OpenAI's multilingual **Whisper large-v3-turbo** model, the
  **Silero** voice detector and the Windows CPU build of **whisper.cpp** 1.9.2. All three use the
  MIT license.
  [Whisper](https://github.com/openai/whisper/blob/main/LICENSE) · [whisper.cpp](https://github.com/ggml-org/whisper.cpp/blob/v1.9.2/LICENSE) · [Silero VAD](https://github.com/snakers4/silero-vad/blob/master/LICENSE)

### Parakeet Ultra (Windows x64)
- **Model:** Parakeet Ultra by Moondream (https://huggingface.co/moondream/parakeet-ultra),
  **License:** CC-BY-4.0 (https://creativecommons.org/licenses/by/4.0/legalcode). Downloaded on
  first use, not part of the installer. **Changed:** converted to GGUF and quantized to Q4_K_M by
  handy-computer (https://huggingface.co/handy-computer/parakeet-ultra-gguf).
- **Engine:** **transcribe.cpp** 0.6.0, linked into Ducky's program. **License:** MIT,
  Copyright (c) 2026 The transcribe.cpp authors.
  Source: https://github.com/handy-computer/transcribe.cpp/tree/v0.6.0. It contains:
  - **ggml**: MIT, Copyright (c) 2023-2026 The ggml authors (https://github.com/ggml-org/ggml)
  - **Silero VAD**: MIT, Copyright (c) 2020-present Silero Team (https://github.com/snakers4/silero-vad)
  - **miniz**: MIT, Copyright 2013-2014 RAD Game Tools and Valve Software, Copyright 2010-2014
    Rich Geldreich and Tenacious Software LLC (https://github.com/richgel999/miniz)

The MIT license's text, the same for these and for thinking-orbs below:

> Permission is hereby granted, free of charge, to any person obtaining a copy of this software
> and associated documentation files (the "Software"), to deal in the Software without
> restriction, including without limitation the rights to use, copy, modify, merge, publish,
> distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the
> Software is furnished to do so, subject to the following conditions:
>
> The above copyright notice and this permission notice shall be included in all copies or
> substantial portions of the Software.
>
> THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING
> BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
> NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
> DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
> OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

## Downloaded on first use — sandbox tools

A sandbox gets these pinned tools when it first asks for them; each entry names the systems it
is pinned for. Each download is checked against its SHA-256 before it is unpacked or run, and
lands under `%LOCALAPPDATA%\UEFN-Ducky\tools\sandbox\`. The container images at the end are
pinned by digest and land in Ducky's Linux VM instead. Everything here comes straight from its
publisher to the user's PC; Ducky passes none of it on.

### Node.js
- **Version:** 24.21.0, 22.24.0 and 26.15.1 (Windows, macOS and Linux, x64 and arm64)
- **License:** MIT (Node's `LICENSE`); the same `LICENSE` file in the download lists the
  licences of the parts Node bundles
- **Source:** https://nodejs.org · https://github.com/nodejs/node/tree/v24.21.0 ·
  https://github.com/nodejs/node/tree/v22.24.0 · https://github.com/nodejs/node/tree/v26.15.1
- Downloaded on first use; not part of the installer.

### uv
- **Version:** 0.12.23 (Windows x64 and arm64)
- **License:** MIT OR Apache-2.0 (uv's `Cargo.toml` and `README`)
- **Source:** https://github.com/astral-sh/uv/tree/0.12.23
- Downloaded on first use; not part of the installer.

### Python (installed by uv for sandboxes)
- **Version:** CPython 3.12, and CPython 3.13 or 3.14 when a project asks for one
  (`uv python install <version>`: the newest release of that line uv knows; Windows, through
  the uv above)
- **License:** PSF-2.0 (CPython's `LICENSE`, which also holds the older BeOpen, CNRI and CWI
  licences, and 0BSD for the examples in the documentation); the install carries the licence files of the
  libraries it bundles. This is not the app's own Python listed under Bundled dependencies.
- **Source:** https://www.python.org · builds from https://github.com/astral-sh/python-build-standalone
- Downloaded on first use; not part of the installer.

### MinGit (Git for Windows)
- **Version:** 2.56.0.2 (Windows x64 and arm64)
- **License:** GPL-2.0-only (Git's `COPYING`); the archive carries the licences of the
  components it bundles
- **Source:** https://github.com/git-for-windows/git/releases/tag/v2.56.0.windows.2
- Downloaded on first use; not part of the installer.

### rustup-init and the Rust toolchain (walled Windows sandboxes)
- **Version:** rustup-init 1.29.3 (x86_64-pc-windows-gnu on x64, aarch64-pc-windows-gnullvm on
  arm64), installing the stable toolchain of the same host
- **License:** MIT OR Apache-2.0 (rustup's `Cargo.toml`, Rust's `COPYRIGHT`); the toolchain's
  third-party parts are listed in the `COPYRIGHT.html` shipped with it
- **Source:** https://github.com/rust-lang/rustup · https://github.com/rust-lang/rust ·
  https://static.rust-lang.org/rustup/archive/1.29.3/x86_64-pc-windows-gnu/rustup-init.exe
- Downloaded on first use; not part of the installer.

### llvm-mingw (the Rust toolchain's linker on Windows arm64)
- **Version:** 20261215 (`llvm-mingw-20261215-ucrt-aarch64.zip`)
- **License:** ISC for llvm-mingw's own scripts and wrappers; the toolchain in it is under the
  licences of its projects, above all LLVM's Apache-2.0 with the LLVM exceptions (llvm-mingw's
  `LICENSE.txt`)
- **Source:** https://github.com/mstorsjo/llvm-mingw/tree/20261215
- Downloaded on first use; not part of the installer.

### Go
- **Version:** 1.27.5 and 1.26.12 (Windows, macOS and Linux, x64 and arm64)
- **License:** BSD-3-Clause (Go's `LICENSE`, © The Go Authors)
- **Source:** https://go.dev/dl/ · https://github.com/golang/go/tree/go1.27.5 ·
  https://github.com/golang/go/tree/go1.26.12
- Downloaded on first use; not part of the installer.

### Java (Eclipse Temurin JDK)
- **Version:** 25.0.5.1+2, 21.0.13.1+2 and 17.0.21.1+2 (Windows x64; macOS and Linux, x64 and arm64)
- **License:** GPL-2.0 with the Classpath Exception (OpenJDK's `LICENSE`)
- **Source:** https://adoptium.net · binaries from
  https://github.com/adoptium/temurin25-binaries, https://github.com/adoptium/temurin21-binaries
  and https://github.com/adoptium/temurin17-binaries · source code at
  https://github.com/adoptium/jdk25u, https://github.com/adoptium/jdk21u and
  https://github.com/adoptium/jdk17u
- Downloaded on first use; not part of the installer.

### .NET SDK
- **Version:** 10.0.405 and 11.0.101 (Windows, macOS and Linux, x64 and arm64)
- **License:** on macOS and Linux MIT. On Windows Microsoft distributes it under the **.NET Library
  License** (https://dotnet.microsoft.com/dotnet_library_license.htm): it covers `coreclr.dll`,
  `Microsoft.DiaSymReader.Native.*.dll` and some WPF files; `D3DCompiler_47_cor3.dll` is under
  the Windows SDK License (https://learn.microsoft.com/legal/windows-sdk/license) and the
  other files are MIT. The .NET Library License lets you install and use any number of copies
  to design, develop and test your programs; using it means accepting it. It also says that the
  software may collect usage data: Ducky switches the .NET command line's telemetry off in its
  sandboxes. Before the first download on Windows Ducky shows the link and asks for a yes. The
  text comes with the download (`LICENSE.txt`). Microsoft's list:
  https://github.com/dotnet/core/blob/main/license-information-windows.md
- **Source:** https://dotnet.microsoft.com · https://github.com/dotnet/core
- Downloaded on first use; not part of the installer.

### Bun
- **Version:** 1.5.0 and 1.4.5 (Windows, macOS and Linux, x64 and arm64)
- **License:** MIT for Bun itself. It statically links JavaScriptCore and WebKit (LGPL-2) and
  TinyCC (LGPL-2.1); Bun's `LICENSE.md` lists these and every other linked part, and says how
  to relink Bun with a changed WebKit (https://github.com/oven-sh/webkit)
- **Source:** https://github.com/oven-sh/bun/tree/bun-v1.5.0 ·
  https://github.com/oven-sh/bun/tree/bun-v1.4.5
- Downloaded on first use; not part of the installer.

### Deno
- **Version:** 2.9.10 and 2.8.3 (Windows, macOS and Linux, x64 and arm64)
- **License:** MIT (Deno's `LICENSE.md`, © the Deno authors)
- **Source:** https://github.com/denoland/deno/tree/v2.9.10 ·
  https://github.com/denoland/deno/tree/v2.8.3
- Downloaded on first use; not part of the installer.

### PHP
- **Version:** 8.5.14 and 8.4.29 (Windows x64, not thread safe)
- **License:** PHP License 3.01 (PHP's `LICENSE`); the Zend Engine in it is under the Zend
  Engine License 2.00 (`Zend/LICENSE`). This product includes PHP software, freely available
  from <http://www.php.net/software/>. This product includes the Zend Engine, freely available
  at http://www.zend.com
- **Source:** https://www.php.net · https://github.com/php/php-src/tree/php-8.5.14 ·
  https://github.com/php/php-src/tree/php-8.4.29
- Downloaded on first use; not part of the installer.

### Podman
- **Version:** 6.2.1 (the client for Windows x64 and arm64)
- **License:** Apache-2.0 (Podman's `LICENSE`)
- **Source:** https://github.com/containers/podman/tree/v6.2.1
- Downloaded on first use; not part of the installer.

### Docker Compose
- **Version:** 5.8.1 (Windows and Linux, x64 and arm64)
- **License:** Apache-2.0 (Compose's `LICENSE`)
- **Source:** https://github.com/docker/compose/tree/v5.8.1
- Downloaded on first use; not part of the installer.

### kind (makes the Kubernetes clusters)
- **Version:** 0.33.0 (Windows x64; macOS and Linux, x64 and arm64), with its node images
  `kindest/node` for Kubernetes 1.37.0, 1.36.4, 1.35.8 and 1.34.11, pinned by digest
- **License:** Apache-2.0 (kind's `LICENSE`). A node image is Debian with Kubernetes, containerd,
  runc and other programs in it, each under its own licence; the image holds their texts in
  `/LICENSES`
- **Source:** https://github.com/kubernetes-sigs/kind/tree/v0.33.0
- Downloaded on first use, the images into Ducky's Linux VM; not part of the installer.

### kubectl
- **Version:** 1.37.4 (Windows, macOS and Linux, x64 and arm64)
- **License:** Apache-2.0 (Kubernetes' `LICENSE`)
- **Source:** https://github.com/kubernetes/kubernetes/tree/v1.37.4
- Downloaded on first use; not part of the installer.

### Helm
- **Version:** 4.3.3 (Windows, macOS and Linux, x64 and arm64)
- **License:** Apache-2.0 (Helm's `LICENSE`)
- **Source:** https://github.com/helm/helm/tree/v4.3.3
- Downloaded on first use; not part of the installer.

### Lima (runs Ducky's Linux VM on macOS and Linux)
- **Version:** 2.3.1 (macOS and Linux, x64 and arm64)
- **License:** Apache-2.0 (Lima's `LICENSE`)
- **Source:** https://github.com/lima-vm/lima/tree/v2.3.1
- Downloaded on first use; not part of the installer.

### Fedora Linux (the system of Ducky's Linux VM)
- **Version:** on Windows the Fedora image that Podman 6.2.1 fetches for its machine
  (`quay.io/podman/machine-os`); on macOS and Linux the Fedora 45 cloud image of Lima 2.3.1
- **License:** MIT for Fedora as a compilation (© Fedora Project Authors); each package in it,
  the GPL-2.0 Linux kernel among them, has its own licence, kept in the VM under
  `/usr/share/licenses`. Podman's build files for its image are Apache-2.0
- **Source:** https://fedoraproject.org · source code of every package at
  https://dl.fedoraproject.org/pub/fedora/linux/releases/ ·
  https://github.com/containers/podman-machine-os
- Downloaded when the VM is set up; not part of the installer.

### Debian, Ubuntu, Fedora and Alpine (container images; the system of a sandbox in the VM)
- **Version:** Debian stable (slim), Ubuntu 24.04, Fedora 45 and Alpine 3.25, official Docker Hub
  images pinned by digest; Ducky adds packages of the same system on the user's PC
- **License:** each package has its own licence; the images keep Debian's and Ubuntu's texts in
  `/usr/share/doc` and Fedora's in `/usr/share/licenses`
- **Source:** https://www.debian.org · https://ubuntu.com · https://fedoraproject.org ·
  https://alpinelinux.org
- Downloaded on first use into Ducky's Linux VM; not part of the installer.

### Grype (container image; scans images for known holes)
- **Version:** 0.124.0 (`ghcr.io/anchore/grype`, pinned by digest)
- **License:** Apache-2.0 (Grype's `LICENSE`)
- **Source:** https://github.com/anchore/grype/tree/v0.124.0
- Downloaded on first use into Ducky's Linux VM; not part of the installer.

### cosign (container image; checks image signatures)
- **Version:** 3.1.7 (`ghcr.io/sigstore/cosign/cosign`, pinned by digest; x64)
- **License:** Apache-2.0 (cosign's `LICENSE`)
- **Source:** https://github.com/sigstore/cosign/tree/v3.1.7
- Downloaded on first use into Ducky's Linux VM; not part of the installer.

### llama.cpp (container image; runs local AI models)
- **Version:** build b13681 (`ghcr.io/ggml-org/llama.cpp`, pinned by digest; x64 and arm64, each
  with a build for NVIDIA GPUs)
- **License:** MIT (llama.cpp's `LICENSE`, © The ggml authors). The image also holds Ubuntu
  packages, FFmpeg among them, under their own licences. The build for NVIDIA GPUs stands on
  NVIDIA's CUDA runtime image (`nvidia/cuda` 12.8.1), whose CUDA libraries are NVIDIA's
  proprietary software under its End User License Agreement (https://docs.nvidia.com/cuda/eula/):
  it lets you install and use them on systems with NVIDIA GPUs, and they may not be passed on by
  themselves. That build is fetched only when a model is to run on the GPU, and only after an
  adult said yes to those terms, which Ducky shows first
- **Source:** https://github.com/ggml-org/llama.cpp/tree/b13681
- Downloaded on first use into Ducky's Linux VM; not part of the installer. Each model has its
  own licence, named on its Hugging Face page.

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

### thinking-orbs
- **Version:** 0.3.2
- **License:** MIT, Copyright (c) 2026 Jakub Antalik
- **Source:** https://github.com/Jakubantalik/Libraries.dev (`packages/thinking-orbs`)
- Used by the control-panel web UI for the moving orb of dictation and live voice.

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
