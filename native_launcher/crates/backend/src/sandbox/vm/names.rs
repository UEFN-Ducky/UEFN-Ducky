//! Short image names get a registry the way Docker does (S7.11): `alpine` is
//! `docker.io/library/alpine`, `bitnami/git` is `docker.io/bitnami/git`, and a name that
//! already names a registry (`ghcr.io/x/y`, `localhost:5000/x`) is left alone. Podman would
//! otherwise stop and ask which registry to use.
//!
//! A chat's own built image (S7.2's `ducky-<short>/<tag>`, recorded by S6.17) resolves to
//! its local name; another chat's internal image is refused. Dockerfile `FROM` lines are not
//! rewritten: the VM's registries file ([`REGISTRIES_CONF`]) covers them.

use std::time::Duration;

use super::build::{image_name, short, tag_ok};
use super::run_image::image_ok;
use super::{JobSpec, OwnerKey};

/// The registry a short name goes to.
pub const DEFAULT_REGISTRY: &str = "docker.io";
/// Where the VM keeps Ducky's registries file (Podman machine and Lima alike).
pub const REGISTRIES_PATH: &str = "/etc/containers/registries.conf.d/ducky.conf";
/// Short names search Docker Hub and never prompt.
pub const REGISTRIES_CONF: &str = "unqualified-search-registries = [\"docker.io\"]\nshort-name-mode = \"permissive\"\n";
const SETUP_TIMEOUT: Duration = Duration::from_secs(60);

/// The full name Podman pulls or runs for `name`, asked by `owner`. `owned` says whether an
/// internal image (`ducky-<short>/<tag>`) is recorded for this chat and present (S6.17).
pub fn qualify(owner: &OwnerKey, name: &str, owned: impl Fn(&str) -> bool) -> Result<String, String> {
    image_ok(name)?;
    let own = image_name(owner, name);
    if tag_ok(name) && owned(&own) {
        return Ok(format!("localhost/{own}"));
    }
    let local = name.strip_prefix("localhost/").unwrap_or(name);
    if let Some((first, _)) = local.split_once('/') {
        if first.starts_with("ducky-") && !first.contains('.') && !first.contains(':') {
            let mine = format!("ducky-{}", short(owner));
            if first != mine || !owned(local) {
                return Err(format!("{name} is not one of this chat's images. Build it here first, or use a public image."));
            }
            return Ok(format!("localhost/{local}"));
        }
    }
    Ok(with_registry(name))
}

/// Docker's rule alone: `alpine` → `docker.io/library/alpine`, `a/b` → `docker.io/a/b`, a
/// name whose first part has a `.` or `:` or is `localhost` stays as it is.
pub fn with_registry(name: &str) -> String {
    match name.split_once('/') {
        None => format!("{DEFAULT_REGISTRY}/library/{name}"),
        Some((first, _)) if first.contains('.') || first.contains(':') || first == "localhost" => name.to_string(),
        Some(_) => format!("{DEFAULT_REGISTRY}/{name}"),
    }
}

/// A compose or Kubernetes file with every `image:` value qualified: the checked copy that
/// runs (S7.11 step 2). The person's file is never touched.
pub fn qualify_images(text: &str, owner: &OwnerKey, owned: impl Fn(&str) -> bool) -> Result<String, String> {
    let mut out = String::with_capacity(text.len() + 64);
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches(['\n', '\r']);
        let indent = body.len() - body.trim_start().len();
        let rest = &body[indent..];
        let (dash, rest) = match rest.strip_prefix("- ") {
            Some(after) => ("- ", after.trim_start()),
            None => ("", rest),
        };
        let Some(value) = rest.strip_prefix("image:") else {
            out.push_str(line);
            continue;
        };
        // ponytail: plain `image: name` lines only (quotes ok, trailing `# comment` dropped);
        // flow maps and anchors pass through unqualified, the registries file still covers them.
        let value = value.split(" #").next().unwrap_or("").trim();
        let quote = if value.starts_with('"') || value.starts_with('\'') { &value[..1] } else { "" };
        let bare = value.trim_matches(['"', '\'']);
        if bare.is_empty() || bare.contains("${") {
            out.push_str(line);
            continue;
        }
        let full = qualify(owner, bare, &owned)?;
        out.push_str(&format!("{}{dash}image: {quote}{full}{quote}{}", &body[..indent], &line[body.len()..]));
    }
    Ok(out)
}

/// Shell script that writes [`REGISTRIES_CONF`] to [`REGISTRIES_PATH`]; Lima's provision
/// script (S6.3) embeds it as is.
pub fn setup_script() -> String {
    format!("mkdir -p /etc/containers/registries.conf.d && printf '%s' '{REGISTRIES_CONF}' > {REGISTRIES_PATH}")
}

/// The machine-setup job: `podman machine ssh <machine> sudo sh -c '<script>'`. For the Mac
/// and Linux machine set-up; Windows runs [`setup_script`] through its own `Podman::sh`.
/// `podman machine ssh` joins its argv into one remote line, so the script travels as one
/// single-quoted argument.
pub fn setup_job(machine: &str) -> JobSpec {
    JobSpec {
        program: "podman".into(),
        args: ["machine", "ssh", machine, "sudo", "sh", "-c", &sh_quote(&setup_script())].iter().map(|a| a.to_string()).collect(),
        cwd: None,
        env: Vec::new(),
        timeout: SETUP_TIMEOUT,
    }
}

/// `text` as one single-quoted word for a POSIX shell (`'` becomes `'\''`).
pub fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a POSIX shell makes of a line of single-quoted and bare words.
    fn sh_words(line: &str) -> Vec<String> {
        let (mut words, mut word, mut quoted, mut any) = (Vec::new(), String::new(), false, false);
        let mut chars = line.chars();
        while let Some(c) = chars.next() {
            match c {
                '\'' => {
                    quoted = !quoted;
                    any = true;
                }
                '\\' if !quoted => word.extend(chars.next()),
                ' ' if !quoted => {
                    if any || !word.is_empty() {
                        words.push(std::mem::take(&mut word));
                    }
                    any = false;
                }
                c => word.push(c),
            }
        }
        if any || !word.is_empty() {
            words.push(word);
        }
        words
    }

    fn owner() -> OwnerKey {
        OwnerKey::new("b2e65e88-ecd9", "box")
    }

    fn none(_: &str) -> bool {
        false
    }

    #[test]
    fn a_bare_name_goes_to_docker_hubs_library() {
        assert_eq!(qualify(&owner(), "alpine", none).unwrap(), "docker.io/library/alpine");
        assert_eq!(qualify(&owner(), "-v", none).unwrap_err(), "Not an image name: -v", "image_ok runs first");
    }

    #[test]
    fn a_user_slash_name_goes_to_docker_hub() {
        assert_eq!(qualify(&owner(), "bitnami/git", none).unwrap(), "docker.io/bitnami/git");
    }

    #[test]
    fn a_name_with_a_registry_is_left_alone() {
        for name in ["ghcr.io/x/y", "localhost:5000/x", "localhost/x", "docker.io/library/alpine:3"] {
            assert_eq!(qualify(&owner(), name, none).unwrap(), name);
        }
    }

    #[test]
    fn only_the_owners_internal_tag_resolves() {
        let owned = |n: &str| n == "ducky-b2e65e88/app:1";
        assert_eq!(qualify(&owner(), "app:1", owned).unwrap(), "localhost/ducky-b2e65e88/app:1");
        assert_eq!(qualify(&owner(), "ducky-b2e65e88/app:1", owned).unwrap(), "localhost/ducky-b2e65e88/app:1");
        assert_eq!(qualify(&owner(), "localhost/ducky-b2e65e88/app:1", owned).unwrap(), "localhost/ducky-b2e65e88/app:1");
        for other in ["ducky-0123abcd/app:1", "localhost/ducky-0123abcd/app:1", "ducky-b2e65e88/gone:1"] {
            assert!(qualify(&owner(), other, owned).unwrap_err().contains("not one of this chat's images"), "{other}");
        }
        assert_eq!(qualify(&owner(), "app:2", owned).unwrap(), "docker.io/library/app:2", "no own image: public");
    }

    #[test]
    fn tags_and_digests_stay() {
        assert_eq!(qualify(&owner(), "alpine:3.20", none).unwrap(), "docker.io/library/alpine:3.20");
        assert_eq!(qualify(&owner(), "alpine@sha256:abc", none).unwrap(), "docker.io/library/alpine@sha256:abc");
        assert_eq!(qualify(&owner(), "bitnami/git:2@sha256:abc", none).unwrap(), "docker.io/bitnami/git:2@sha256:abc");
    }

    #[test]
    fn compose_and_kube_images_are_qualified_in_the_checked_copy() {
        let compose = "services:\n  web:\n    image: nginx:1.27 # front\n  db:\n    image: \"ghcr.io/x/pg\"\n  env:\n    image: ${IMG}\r\n";
        assert_eq!(
            qualify_images(compose, &owner(), none).unwrap(),
            "services:\n  web:\n    image: docker.io/library/nginx:1.27\n  db:\n    image: \"ghcr.io/x/pg\"\n  env:\n    image: ${IMG}\r\n"
        );
        let kube = "spec:\n  containers:\n    - image: bitnami/git\n      name: git\n";
        assert_eq!(qualify_images(kube, &owner(), none).unwrap(), "spec:\n  containers:\n    - image: docker.io/bitnami/git\n      name: git\n");
        assert!(qualify_images("    image: ducky-0123abcd/x\n", &owner(), none).is_err());
    }

    #[test]
    fn machine_setup_writes_the_registries_file() {
        let job = setup_job("ducky");
        assert!(job.validate().is_ok());
        assert_eq!(&job.args[..6], ["machine", "ssh", "ducky", "sudo", "sh", "-c"]);
        let script = &sh_words(&job.args[6])[0];
        assert!(script.ends_with(&format!("> {REGISTRIES_PATH}")), "{script}");
        assert!(script.contains(r#"unqualified-search-registries = ["docker.io"]"#));
        assert!(script.contains(r#"short-name-mode = "permissive""#));
    }

    #[test]
    fn the_setup_job_sends_its_script_as_one_argument() {
        let job = setup_job("ducky");
        assert_eq!(&job.args[3..6], ["sudo", "sh", "-c"]);
        assert_eq!(job.args.len(), 7, "one element after sh -c");
        assert!(job.args[6].starts_with("'mkdir -p /etc/containers/registries.conf.d && "), "{}", job.args[6]);
        // The remote shell sees the joined line; the script must come back whole.
        let remote = sh_words(&job.args[3..].join(" "));
        assert_eq!(remote, ["sudo", "sh", "-c", &setup_script()]);
    }

    #[test]
    fn a_quote_inside_the_script_survives() {
        for text in ["printf '%s' 'a b' > /x", "it's", "''", ""] {
            assert_eq!(sh_words(&sh_quote(text)), [text], "{text}");
        }
    }
}
