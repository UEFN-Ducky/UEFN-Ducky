//! The name and icon of the engine's programs on Windows. Podman, its two helpers, compose,
//! kind, kubectl and helm come unsigned and without version info: Task Manager shows them with a
//! blank icon and their file's name, and `win-sshproxy.exe`, whose starter ends at once, as a row
//! nobody can tell the owner of. Ducky's own copies get Ducky's icon and say what they are.
//!
//! Only files in Ducky's tools folder are touched, after their download was hash-checked. A
//! program that has version info already or is signed stays as it is, and one that can't be
//! labelled now (it runs, the disk is full) works on without a label until the next start.

/// Label the engine's programs in `folder`. Call from `spawn_blocking`.
#[cfg(not(windows))]
pub fn tools_in(_folder: &std::path::Path) {}

#[cfg(windows)]
pub use on_windows::tools_in;

#[cfg(windows)]
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
mod on_windows {
    use std::ffi::c_void;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    /// The file, and what stands behind "UEFN Ducky" in its description.
    const TOOLS: [(&str, &str); 7] = [
        ("podman.exe", "Podman"),
        ("win-sshproxy.exe", "Podman connection"),
        ("gvproxy.exe", "Podman network"),
        ("docker-compose.exe", "Compose"),
        ("kind.exe", "kind"),
        ("kubectl.exe", "kubectl"),
        ("helm.exe", "Helm"),
    ];
    const ICON: &[u8] = include_bytes!("../../../../../build/app_icon.ico");
    const ENGLISH: u16 = 0x0409;
    const RT_ICON: u16 = 3;
    const RT_GROUP_ICON: u16 = 14;
    const RT_VERSION: u16 = 16;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn BeginUpdateResourceW(file: *const u16, delete_existing: i32) -> *mut c_void;
        fn UpdateResourceW(update: *mut c_void, kind: *const u16, name: *const u16, language: u16, data: *const c_void, size: u32) -> i32;
        fn EndUpdateResourceW(update: *mut c_void, discard: i32) -> i32;
    }
    #[link(name = "version")]
    unsafe extern "system" {
        fn GetFileVersionInfoSizeW(file: *const u16, ignored: *mut u32) -> u32;
    }

    pub fn tools_in(folder: &Path) {
        for (file, what) in TOOLS {
            let exe = folder.join(file);
            if exe.is_file() && !has_version_info(&exe) && !signed(&exe) {
                let _ = label(&exe, &format!("UEFN Ducky ({what})"));
            }
        }
    }

    /// Through a copy beside it: a label that fails half-way never leaves a broken program, and
    /// Windows refuses to replace one that runs.
    fn label(exe: &Path, description: &str) -> io::Result<()> {
        let copy = exe.with_extension(format!("label-{}", std::process::id()));
        let done = std::fs::copy(exe, &copy).and_then(|_| stamp(&copy, description)).and_then(|()| std::fs::rename(&copy, exe));
        if done.is_err() {
            let _ = std::fs::remove_file(&copy);
        }
        done
    }

    /// Write Ducky's icon and a version block with `description` into the program at `exe`.
    fn stamp(exe: &Path, description: &str) -> io::Result<()> {
        let (group, icons) = icon_resources(ICON).ok_or_else(|| io::Error::other("Ducky's icon can't be read"))?;
        let version = version_block(description, &version_of(exe));
        let path = wide(exe);
        // SAFETY: `path` ends in a zero and outlives the call.
        let update = unsafe { BeginUpdateResourceW(path.as_ptr(), 0) };
        if update.is_null() {
            return Err(io::Error::last_os_error());
        }
        let icons = icons.iter().enumerate().map(|(at, image)| (RT_ICON, at as u16 + 1, *image));
        let mut failed = None;
        for (kind, name, data) in icons.chain([(RT_GROUP_ICON, 1, group.as_slice()), (RT_VERSION, 1, version.as_slice())]) {
            // SAFETY: a number below 65536 stands for itself where a name's pointer could be
            // (MAKEINTRESOURCE); `data` is copied before the call returns.
            let written = unsafe { UpdateResourceW(update, kind as usize as *const u16, name as usize as *const u16, ENGLISH, data.as_ptr().cast(), data.len() as u32) };
            if written == 0 {
                failed = Some(io::Error::last_os_error());
                break;
            }
        }
        // SAFETY: the handle of the call above, given back once.
        let ended = unsafe { EndUpdateResourceW(update, i32::from(failed.is_some())) };
        match failed {
            Some(error) => Err(error),
            None if ended == 0 => Err(io::Error::last_os_error()),
            None => Ok(()),
        }
    }

    fn has_version_info(exe: &Path) -> bool {
        let path = wide(exe);
        let mut ignored = 0;
        // SAFETY: `path` ends in a zero; `ignored` is this function's own.
        unsafe { GetFileVersionInfoSizeW(path.as_ptr(), &mut ignored) > 0 }
    }

    /// Whether the program carries a signature, which a label would break. Unreadable: yes.
    fn signed(exe: &Path) -> bool {
        use std::io::Read;
        let mut head = Vec::new();
        let read = std::fs::File::open(exe).and_then(|file| file.take(4096).read_to_end(&mut head));
        read.is_err() || signature_size(&head) != Some(0)
    }

    /// The size of a 64-bit program's signature: the fifth data directory of its header.
    fn signature_size(head: &[u8]) -> Option<u32> {
        let number = |at: usize| head.get(at..at + 4).map(|four| u32::from_le_bytes([four[0], four[1], four[2], four[3]]));
        let header = number(0x3c)? as usize;
        let optional = header + 24;
        let sixty_four = head.get(header..header + 4)? == b"PE\0\0" && head.get(optional..optional + 2)? == [0x0b, 0x02];
        sixty_four.then(|| number(optional + 112 + 4 * 8 + 4)).flatten()
    }

    /// An `.ico` file as a program holds it: the list of its pictures, then each picture.
    fn icon_resources(ico: &[u8]) -> Option<(Vec<u8>, Vec<&[u8]>)> {
        let count = u16::from_le_bytes([*ico.get(4)?, *ico.get(5)?]);
        let (mut group, mut images) = (ico.get(..6)?.to_vec(), Vec::new());
        for at in 0..usize::from(count) {
            let entry = ico.get(6 + at * 16..22 + at * 16)?;
            let number = |from: usize| u32::from_le_bytes([entry[from], entry[from + 1], entry[from + 2], entry[from + 3]]) as usize;
            images.push(ico.get(number(12)..number(12) + number(8))?);
            // The same row, with the picture's number where the file had its place.
            group.extend(&entry[..12]);
            group.extend((at as u16 + 1).to_le_bytes());
        }
        Some((group, images))
    }

    /// The program's own version, out of the folder Ducky put it in (`podman-6.2.1`).
    fn version_of(exe: &Path) -> String {
        let number = |part: &&str| part.contains('.') && part.split('.').all(|digits| digits.parse::<u16>().is_ok());
        let named = |folder: &Path| folder.file_name()?.to_str()?.split('-').find(number).map(str::to_string);
        exe.ancestors().skip(1).find_map(named).unwrap_or_else(|| "1.0".into())
    }

    /// A `VS_VERSIONINFO` resource. .NET (PowerShell too) shows no name of a program whose
    /// version is missing.
    fn version_block(description: &str, version: &str) -> Vec<u8> {
        let mut numbers: Vec<u32> = version.split('.').map(|digits| digits.parse().unwrap_or(0)).collect();
        numbers.resize(4, 0);
        let (high, low) = ((numbers[0] << 16) | numbers[1], (numbers[2] << 16) | numbers[3]);
        // Signature, layout version, the file's and the product's version, flag mask, flags, Windows NT, app.
        let fixed: Vec<u8> = [0xfeef_04bd, 0x1_0000, high, low, high, low, 0x3f, 0, 0x4_0004, 1, 0, 0, 0].iter().flat_map(|number: &u32| number.to_le_bytes()).collect();
        let words = [
            ("CompanyName", "UEFN Ducky"),
            ("FileDescription", description),
            ("FileVersion", version),
            ("ProductName", "UEFN Ducky"),
            ("ProductVersion", version),
            ("Comments", "An open source program. UEFN Ducky added this name and icon to its own copy."),
        ];
        let strings: Vec<Vec<u8>> = words
            .iter()
            .map(|(key, value)| {
                let value: Vec<u16> = value.encode_utf16().chain([0]).collect();
                let bytes: Vec<u8> = value.iter().flat_map(|unit| unit.to_le_bytes()).collect();
                block(key, &bytes, value.len(), true, &[])
            })
            .collect();
        let table = block("040904B0", &[], 0, true, &strings);
        let translation = block("Translation", &0x04b0_0409_u32.to_le_bytes(), 4, false, &[]);
        let children = [block("StringFileInfo", &[], 0, true, &[table]), block("VarFileInfo", &[], 0, true, &[translation])];
        block("VS_VERSION_INFO", &fixed, fixed.len(), false, &children)
    }

    /// One block of a version resource: its length, its value's length (in letters for text),
    /// text or not, its key, its value, the blocks inside; each part starts at a multiple of 4.
    fn block(key: &str, value: &[u8], value_length: usize, text: bool, children: &[Vec<u8>]) -> Vec<u8> {
        let even = |out: &mut Vec<u8>| out.resize(out.len().next_multiple_of(4), 0);
        let mut out = vec![0, 0];
        out.extend((value_length as u16).to_le_bytes());
        out.extend(u16::from(text).to_le_bytes());
        out.extend(key.encode_utf16().chain([0]).flat_map(|unit| unit.to_le_bytes()));
        even(&mut out);
        out.extend(value);
        for child in children {
            even(&mut out);
            out.extend(child);
        }
        let length = (out.len() as u16).to_le_bytes();
        out[..2].copy_from_slice(&length);
        out
    }

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain([0]).collect()
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::path::PathBuf;
        use std::process::Command;

        #[link(name = "version")]
        unsafe extern "system" {
            fn GetFileVersionInfoW(file: *const u16, ignored: u32, size: u32, data: *mut c_void) -> i32;
            fn VerQueryValueW(data: *const c_void, name: *const u16, value: *mut *mut c_void, length: *mut u32) -> i32;
        }

        /// What Windows itself reads out of `exe`, as Task Manager does.
        fn said(exe: &Path, key: &str) -> Option<String> {
            let path = wide(exe);
            // SAFETY: zero-ended names; the buffer has the size Windows asked for and outlives `value`.
            unsafe {
                let size = GetFileVersionInfoSizeW(path.as_ptr(), &mut 0);
                let mut data = vec![0u8; size as usize];
                let (mut value, mut length) = (std::ptr::null_mut(), 0);
                let name: Vec<u16> = format!(r"\StringFileInfo\040904B0\{key}").encode_utf16().chain([0]).collect();
                let found = size > 0
                    && GetFileVersionInfoW(path.as_ptr(), 0, size, data.as_mut_ptr().cast()) != 0
                    && VerQueryValueW(data.as_ptr().cast(), name.as_ptr(), &mut value, &mut length) != 0;
                found.then(|| String::from_utf16_lossy(std::slice::from_raw_parts(value.cast::<u16>(), length as usize)).trim_end_matches('\0').to_string())
            }
        }

        struct Folder(PathBuf);
        impl Folder {
            fn new(name: &str) -> Self {
                let at = std::env::temp_dir().join(format!("ducky-label-{name}-{}", std::process::id())).join("podman-6.2.1");
                std::fs::create_dir_all(&at).unwrap();
                Folder(at)
            }
            /// A real little program of Windows under another name, without its icon, name and
            /// texts. (Windows adds nothing to one whose texts are in a language file.)
            fn program(&self, name: &str) -> PathBuf {
                let exe = self.0.join(name);
                std::fs::copy(system("cmd.exe"), &exe).unwrap();
                let path = wide(&exe);
                // SAFETY: as in `stamp`; 1 = drop every resource the file has.
                unsafe { assert!(EndUpdateResourceW(BeginUpdateResourceW(path.as_ptr(), 1), 0) != 0) };
                assert!(!has_version_info(&exe), "blank, as the engine's programs come");
                exe
            }
            fn names(&self) -> Vec<String> {
                let mut names: Vec<String> = std::fs::read_dir(&self.0).unwrap().map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned()).collect();
                names.sort();
                names
            }
        }
        impl Drop for Folder {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
            }
        }

        fn system(name: &str) -> PathBuf {
            PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32").join(name)
        }

        #[test]
        fn a_blank_engine_program_gets_duckys_name_and_still_runs() {
            let folder = Folder::new("blank");
            let (podman, other) = (folder.program("podman.exe"), folder.program("other.exe"));
            let proxy = folder.program("win-sshproxy.exe");
            tools_in(&folder.0);
            assert_eq!(said(&podman, "FileDescription").as_deref(), Some("UEFN Ducky (Podman)"));
            assert_eq!(said(&proxy, "FileDescription").as_deref(), Some("UEFN Ducky (Podman connection)"));
            assert_eq!(said(&podman, "CompanyName").as_deref(), Some("UEFN Ducky"));
            assert!(!has_version_info(&other), "only the engine's own programs");
            // The way PowerShell and other .NET programs read it.
            let read = format!("$v = (Get-Item '{}').VersionInfo; $v.FileDescription + ', ' + $v.ProductVersion", podman.display());
            let shown = Command::new(system(r"WindowsPowerShell\v1.0\powershell.exe")).args(["-NoProfile", "-NonInteractive", "-Command", &read]).env_remove("PSModulePath").output().unwrap();
            assert_eq!(String::from_utf8_lossy(&shown.stdout).trim(), "UEFN Ducky (Podman), 6.2.1", "{shown:?}");
            let ran = Command::new(&podman).args(["/c", "echo works"]).output().unwrap();
            assert!(ran.status.success() && String::from_utf8_lossy(&ran.stdout).trim() == "works", "{ran:?}");
            assert_eq!(folder.names(), ["other.exe", "podman.exe", "win-sshproxy.exe"], "no copy is left");
            // Once is enough: the next start leaves the file alone.
            let before = std::fs::metadata(&podman).unwrap().modified().unwrap();
            tools_in(&folder.0);
            assert_eq!(std::fs::metadata(&podman).unwrap().modified().unwrap(), before);
        }

        #[test]
        fn a_program_that_runs_waits_for_the_next_start() {
            let folder = Folder::new("running");
            let exe = folder.program("kind.exe");
            // It waits for words that never come.
            let mut running = Command::new(&exe).arg("/k").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).spawn().unwrap();
            tools_in(&folder.0);
            let labelled = has_version_info(&exe);
            let _ = running.kill();
            let _ = running.wait();
            assert!(!labelled, "Windows keeps a running program's file");
            assert_eq!(folder.names(), ["kind.exe"], "and no copy is left");
            tools_in(&folder.0);
            assert_eq!(said(&exe, "FileDescription").as_deref(), Some("UEFN Ducky (kind)"));
        }

        #[test]
        fn a_program_with_a_name_or_a_signature_stays_as_it_is() {
            let folder = Folder::new("named");
            let exe = folder.0.join("helm.exe");
            std::fs::copy(system("cmd.exe"), &exe).unwrap();
            let before = std::fs::read(&exe).unwrap();
            tools_in(&folder.0);
            assert!(std::fs::read(&exe).unwrap() == before, "it has version info");

            let mut head = vec![0u8; 1024];
            head[0x3c] = 0x80;
            head[0x80..0x84].copy_from_slice(b"PE\0\0");
            head[0x98..0x9a].copy_from_slice(&[0x0b, 0x02]);
            assert_eq!(signature_size(&head), Some(0));
            head[0x98 + 112 + 36..][..4].copy_from_slice(&9000u32.to_le_bytes());
            assert_eq!(signature_size(&head), Some(9000));
            assert_eq!(signature_size(b"MZ"), None);
            std::fs::write(folder.0.join("odd.exe"), "no program").unwrap();
            assert!(signed(&folder.0.join("odd.exe")) && signed(&folder.0.join("gone.exe")), "unreadable: hands off");
        }

        #[test]
        fn every_set_up_of_an_engine_program_labels_it() {
            for (file, source, set_up) in [
                ("windows.rs", include_str!("vm/windows.rs"), "pub async fn ensure_ready()"),
                ("kind.rs", include_str!("vm/kind.rs"), "pub async fn ensure_tools()"),
                ("compose.rs", include_str!("vm/compose.rs"), "pub async fn ensure_compose("),
            ] {
                let body = &source[source.find(set_up).unwrap_or_else(|| panic!("{file}: {set_up}"))..];
                let body = &body[..body.find("\n}\n").unwrap()];
                let at = body.find("label::tools_in(").unwrap_or_else(|| panic!("{file}: {set_up} labels nothing"));
                assert!(body.find("podman.start()").is_none_or(|start| at < start), "{file}: before anything of it runs");
            }
        }

        #[test]
        fn a_version_comes_from_the_folder() {
            for (exe, version) in [
                (r"C:\t\podman-6.2.1\usr\bin\podman.exe", "6.2.1"),
                (r"C:\t\compose\compose-2.40.3-windows-x64\docker-compose.exe", "2.40.3"),
                (r"C:\Users\a-1.b\k8s\kind.exe", "1.0"),
            ] {
                assert_eq!(version_of(Path::new(exe)), version, "{exe}");
            }
        }

        #[test]
        fn every_picture_of_the_icon_is_there_once() {
            let (group, images) = icon_resources(ICON).unwrap();
            assert!(!images.is_empty() && group.len() == 6 + 14 * images.len());
            assert_eq!(images.iter().map(|image| image.len()).sum::<usize>() + 6 + 16 * images.len(), ICON.len());
            assert!(icon_resources(&ICON[..100]).is_none());
        }
    }
}
