//! The safe options of `docker run` beyond a container's own [`Spec`](super::containers::Spec).
//!
//! Every field is checked before it becomes a flag, and each flag is one `--name=value`
//! argument, so no value can turn into another option. What would open the PC or the VM
//! (`privileged`, added capabilities, devices, host namespaces, …) has no field at all, and
//! [`RunOptions::from_page`] refuses a name it doesn't know instead of dropping it.
//! Sizes are MB, times are seconds.

use std::collections::BTreeMap;
use std::net::IpAddr;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::vm::caps::CapsLevel;

/// The most shared memory a container may ask for.
pub const MAX_SHM_MB: u64 = 1024;
/// A tmpfs with no size named: never the engine's own default, half of the machine's memory.
pub const DEFAULT_TMPFS_MB: u64 = 64;
/// The longest wait between the stop signal and the kill.
pub const MAX_STOP_TIMEOUT_S: u32 = 120;
pub const MAX_NOFILE: u64 = 1_048_576;
/// Bytes; as good as unlimited, and still exact as a number in the page and in the engine.
pub const MAX_CORE: u64 = 1 << 50;
const MAX_HEALTH_S: u32 = 86_400;
const MAX_ITEMS: usize = 64;
const MAX_TEXT: usize = 4096;

/// The label prefixes the engines and Ducky own (the Compose rules' list; a test compares them).
const RESERVED_LABELS: &[&str] = &["com.docker.", "io.podman.", "io.containers.", "io.kubernetes.", "ducky."];
const SIGNALS: &[&str] = &[
    "HUP", "INT", "QUIT", "ILL", "TRAP", "ABRT", "BUS", "FPE", "KILL", "USR1", "SEGV", "USR2", "PIPE", "ALRM", "TERM", "STKFLT", "CHLD",
    "CONT", "STOP", "TSTP", "TTIN", "TTOU", "URG", "XCPU", "XFSZ", "VTALRM", "PROF", "WINCH", "IO", "PWR", "SYS",
];

/// A folder in memory: gone when the container stops.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Tmpfs {
    pub path: String,
    /// MB; 0 = [`DEFAULT_TMPFS_MB`].
    #[serde(default)]
    pub size: u64,
}

impl Tmpfs {
    fn mb(&self) -> u64 {
        if self.size == 0 {
            DEFAULT_TMPFS_MB
        } else {
            self.size
        }
    }
}

/// `nofile`, `nproc` or `core`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Ulimit {
    pub name: String,
    pub soft: u64,
    pub hard: u64,
}

/// A health check of the person's own; 0 keeps the engine's default.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Health {
    /// Run by the image's shell, as `--health-cmd` is.
    pub command: String,
    pub interval: u32,
    pub timeout: u32,
    pub retries: u32,
    pub start_period: u32,
    pub start_interval: u32,
}

/// Empty by default, so an old saved container loads without it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunOptions {
    /// None keeps the image's; an empty list clears it.
    pub entrypoint: Option<Vec<String>>,
    /// A name or number, with `:group` when wanted.
    pub user: String,
    pub group_add: Vec<String>,
    pub hostname: String,
    pub init: bool,
    pub read_only: bool,
    pub tmpfs: Vec<Tmpfs>,
    /// MB; 0 keeps the engine's 64.
    pub shm_size: u64,
    pub ulimits: Vec<Ulimit>,
    pub stop_signal: String,
    pub stop_timeout: Option<u32>,
    pub labels: BTreeMap<String, String>,
    pub dns: Vec<String>,
    pub dns_search: Vec<String>,
    pub dns_option: Vec<String>,
    /// `name:address`.
    pub add_host: Vec<String>,
    pub health: Option<Health>,
    pub no_healthcheck: bool,
    pub cap_drop: Vec<String>,
    /// MB; 0 = none.
    pub memory_reservation: u64,
    /// "" or this VM's own `os/arch`.
    pub platform: String,
    pub tty: bool,
    pub stdin_open: bool,
    /// `--rm`: gone when it ends.
    pub remove_after: bool,
    /// `80`, `53/udp` or `8000-8010`.
    pub expose: Vec<String>,
    pub sysctls: BTreeMap<String, String>,
}

/// Plain text for one argument: no control characters, not endless.
fn text(what: &str, value: &str) -> Result<(), String> {
    if value.chars().any(char::is_control) {
        return Err(format!("{what}: no line breaks or control characters."));
    }
    if value.len() > MAX_TEXT {
        return Err(format!("{what}: at most {MAX_TEXT} characters."));
    }
    Ok(())
}

fn made_of(value: &str, extra: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && value.chars().all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
}

/// A user or group: a name or a number.
fn account_ok(name: &str) -> bool {
    made_of(name, "_.-", 64) && !name.starts_with('-')
}

fn host_name_ok(name: &str, max: usize) -> bool {
    name.len() <= max && name.split('.').all(|part| made_of(part, "-_", 63) && !part.starts_with('-') && !part.ends_with('-'))
}

/// The computer name of a service that keeps data. The engine gives each new container a random
/// one, and programs write it into their data: Chrome's profile lock then names a computer that is
/// gone and the browser closes at once, RabbitMQ starts an empty database.
pub fn lasting_host_name(service: &str) -> Option<String> {
    let name: String = service.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).take(63).collect();
    let name = name.trim_matches('-');
    (!name.is_empty()).then(|| name.to_string())
}

fn guest_path_ok(path: &str) -> bool {
    path.starts_with('/') && path != "/" && !path.contains([':', ',']) && !path.split('/').any(|part| part == ".." || part == ".")
}

/// `80`, `53/udp`, `8000-8010/tcp`.
fn expose_ok(port: &str) -> bool {
    let (range, protocol) = port.split_once('/').unwrap_or((port, "tcp"));
    let (first, last) = range.split_once('-').unwrap_or((range, range));
    let number = |p: &str| p.parse::<u16>().ok().filter(|n| *n > 0 && made_of(p, "", 5));
    matches!(protocol, "tcp" | "udp") && matches!((number(first), number(last)), (Some(a), Some(b)) if a <= b)
}

fn signal_ok(signal: &str) -> bool {
    match signal.parse::<u8>() {
        Ok(number) => (1..=64).contains(&number),
        Err(_) => SIGNALS.contains(&signal.strip_prefix("SIG").unwrap_or(signal)),
    }
}

/// Kernel settings that exist once per network namespace: they change the container alone.
fn sysctl_ok(name: &str) -> bool {
    let own = name.starts_with("net.ipv4.") || name.starts_with("net.ipv6.") || matches!(name, "net.core.somaxconn" | "net.unix.max_dgram_qlen");
    own && made_of(name, "._-", 128) && name.split('.').all(|part| !part.is_empty())
}

/// `name:address` or `name=address`, as Docker takes both, to `(name, address)`.
pub fn split_host(entry: &str) -> Option<(&str, &str)> {
    let at = entry.find([':', '='])?;
    Some((&entry[..at], entry[at + 1..].trim_start_matches('[').trim_end_matches(']')))
}

/// Why `name` can't be a label, if it can't.
pub fn label_problem(name: &str) -> Option<String> {
    if RESERVED_LABELS.iter().any(|prefix| name.starts_with(prefix)) {
        return Some(format!("The label {name} is reserved: Ducky and the engine use its prefix."));
    }
    let bad = name.is_empty() || name.contains(['=', ' ']) || text("label", name).is_err();
    bad.then(|| format!("Not a label name: {name}"))
}

impl RunOptions {
    /// The options as the page or an agent sends them. A name that isn't a field is refused by
    /// name, so `privileged` can't look accepted.
    pub fn from_page(page: &Value) -> Result<Self, String> {
        if page.is_null() {
            return Ok(Self::default());
        }
        let known = serde_json::to_value(Self::default()).unwrap_or_default();
        let given = page.as_object().ok_or("options: a set of named options is needed.")?;
        if let Some(name) = given.keys().find(|name| known.get(name.as_str()).is_none()) {
            return Err(format!("Not an option of a container in Ducky: {name}"));
        }
        let options: Self = serde_json::from_value(page.clone()).map_err(|e| format!("options: {e}"))?;
        options.check()?;
        Ok(options)
    }

    /// Each field on its own.
    pub fn check(&self) -> Result<(), String> {
        let lists = [self.group_add.len(), self.tmpfs.len(), self.ulimits.len(), self.labels.len(), self.dns_search.len(), self.dns_option.len(), self.add_host.len(), self.cap_drop.len(), self.expose.len(), self.sysctls.len()];
        if lists.iter().any(|n| *n > MAX_ITEMS) {
            return Err(format!("At most {MAX_ITEMS} entries per option."));
        }
        for word in self.entrypoint.iter().flatten() {
            text("Entry point", word)?;
        }
        if self.entrypoint.as_ref().is_some_and(|words| words.first().is_some_and(String::is_empty)) {
            return Err("Entry point: the program is empty. An empty list clears the image's own.".into());
        }
        if !self.user.is_empty() {
            let (user, group) = self.user.split_once(':').map_or((self.user.as_str(), None), |(u, g)| (u, Some(g)));
            if !account_ok(user) || group.is_some_and(|g| !account_ok(g)) {
                return Err(format!("User: use a name or number, with a group when wanted, like 1000:1000 (not {}).", self.user));
            }
        }
        for group in &self.group_add {
            // Podman's own word: it would hand over the groups of the user the engine runs as.
            if group == "keep-groups" {
                return Err("Extra group keep-groups isn't allowed: it hands the VM user's groups to the container.".into());
            }
            if !account_ok(group) {
                return Err(format!("Not a group name or number: {group}"));
            }
        }
        if !self.hostname.is_empty() && !host_name_ok(&self.hostname, 64) {
            return Err(format!("Not a host name: {} (letters, digits, '-' and '.')", self.hostname));
        }
        for (i, mount) in self.tmpfs.iter().enumerate() {
            if !guest_path_ok(&mount.path) {
                return Err(format!("Memory folder: an absolute path in the container is needed, not {}", mount.path));
            }
            text("Memory folder", &mount.path)?;
            if self.tmpfs[..i].iter().any(|other| other.path == mount.path) {
                return Err(format!("Memory folder {} is named twice.", mount.path));
            }
        }
        if self.shm_size > MAX_SHM_MB {
            return Err(format!("Shared memory: at most {MAX_SHM_MB} MB."));
        }
        for limit in &self.ulimits {
            let most = match limit.name.as_str() {
                "nofile" => MAX_NOFILE,
                "nproc" => u64::from(super::vm::run_image::PIDS_LIMIT),
                "core" => MAX_CORE,
                other => return Err(format!("Limit {other} can't be set here: use nofile, nproc or core.")),
            };
            if limit.soft > limit.hard || limit.hard > most {
                return Err(format!("Limit {}: the first number must not be above the second, and the second at most {most}.", limit.name));
            }
        }
        if !self.stop_signal.is_empty() && !signal_ok(&self.stop_signal) {
            return Err(format!("Not a stop signal: {} (SIGTERM, SIGINT, SIGQUIT, …)", self.stop_signal));
        }
        if self.stop_timeout.is_some_and(|s| s > MAX_STOP_TIMEOUT_S) {
            return Err(format!("Stop timeout: at most {MAX_STOP_TIMEOUT_S} seconds."));
        }
        for (name, value) in &self.labels {
            if let Some(why) = label_problem(name) {
                return Err(why);
            }
            text(&format!("Label {name}"), value)?;
        }
        if self.dns.len() > 3 {
            return Err("DNS servers: at most 3, a container's resolver reads no more.".into());
        }
        if let Some(server) = self.dns.iter().find(|s| s.parse::<IpAddr>().is_err()) {
            return Err(format!("DNS server: an address is needed, not {server}"));
        }
        if let Some(domain) = self.dns_search.iter().find(|d| *d != "." && !host_name_ok(d, 253)) {
            return Err(format!("Not a search domain: {domain}"));
        }
        if let Some(option) = self.dns_option.iter().find(|o| !made_of(o, "-_:", 64)) {
            return Err(format!("Not a DNS option: {option}"));
        }
        for entry in &self.add_host {
            let Some((name, address)) = split_host(entry) else {
                return Err(format!("Extra host: use name:address, not {entry}"));
            };
            if address == "host-gateway" {
                return Err(format!("Extra host {name}: host-gateway isn't allowed, it would open this PC to the container."));
            }
            if !host_name_ok(name, 253) || address.parse::<IpAddr>().is_err() {
                return Err(format!("Extra host: use name:address, not {entry}"));
            }
        }
        if let Some(health) = &self.health {
            if self.no_healthcheck {
                return Err("Choose one: a health check of your own, or none.".into());
            }
            if health.command.trim().is_empty() {
                return Err("Health check: a command is needed.".into());
            }
            text("Health check", &health.command)?;
            if [health.interval, health.timeout, health.start_period, health.start_interval].iter().any(|s| *s > MAX_HEALTH_S) || health.retries > 100 {
                return Err("Health check: times up to one day and at most 100 tries.".into());
            }
        }
        if let Some(name) = self.cap_drop.iter().find(|c| !made_of(c, "_", 40)) {
            return Err(format!("Not a capability: {name}"));
        }
        if let Some(port) = self.expose.iter().find(|p| !expose_ok(p)) {
            return Err(format!("Exposed port: use 80, 53/udp or 8000-8010, not {port}"));
        }
        for (name, value) in &self.sysctls {
            if !sysctl_ok(name) {
                return Err(format!("Kernel setting {name} isn't allowed: only net.* settings of the container's own network are."));
            }
            text(&format!("Kernel setting {name}"), value)?;
        }
        let here = super::registry::host_platform();
        if !self.platform.is_empty() && self.platform != here {
            return Err(format!("Ducky's Linux VM runs {here}. {} needs emulation, which is slow and only there for builds: pick an image for {here}.", self.platform));
        }
        Ok(())
    }

    /// What lives in memory must fit under the container's memory cap.
    pub fn check_memory(&self, memory_mb: u64) -> Result<(), String> {
        let folders = self.tmpfs.iter().fold(0u64, |sum, t| sum.saturating_add(t.mb()));
        let total = folders.saturating_add(self.shm_size);
        if total > memory_mb {
            return Err(format!("Memory folders and shared memory need {total} MB, the container's limit is {memory_mb} MB: make them smaller or raise the limit."));
        }
        if self.memory_reservation > memory_mb {
            return Err(format!("Reserved memory ({} MB) is above the container's limit of {memory_mb} MB.", self.memory_reservation));
        }
        Ok(())
    }

    /// `rule` is the restart rule wanted beside these options ("" or "no" = none).
    pub fn check_restart(&self, rule: &str) -> Result<(), String> {
        if self.remove_after && !matches!(rule, "" | "no") {
            return Err("Choose one: remove the container when it ends, or start it again.".into());
        }
        Ok(())
    }

    /// The engine's flags for what is set, each checked. A container's create call takes
    /// [`flags_within`](Self::flags_within), which knows its memory cap too.
    pub fn flags(&self) -> Result<Vec<String>, String> {
        self.check()?;
        let mut out: Vec<String> = Vec::new();
        let mut add = |name: &str, value: &str| out.push(format!("--{name}={value}"));
        if let Some(words) = &self.entrypoint {
            // A JSON list keeps each word whole; "" clears the image's entry point.
            let value = if words.is_empty() { String::new() } else { serde_json::to_string(words).map_err(|e| e.to_string())? };
            add("entrypoint", &value);
        }
        for (name, value) in [("user", &self.user), ("hostname", &self.hostname), ("stop-signal", &self.stop_signal), ("platform", &self.platform)] {
            if !value.is_empty() {
                add(name, value);
            }
        }
        for (name, on) in [("init", self.init), ("read-only", self.read_only), ("tty", self.tty), ("interactive", self.stdin_open), ("rm", self.remove_after)] {
            if on {
                add(name, "true");
            }
        }
        for mount in &self.tmpfs {
            add("tmpfs", &format!("{}:size={}m", mount.path, mount.mb()));
        }
        if self.shm_size > 0 {
            add("shm-size", &format!("{}m", self.shm_size));
        }
        for limit in &self.ulimits {
            add("ulimit", &format!("{}={}:{}", limit.name, limit.soft, limit.hard));
        }
        if let Some(seconds) = self.stop_timeout {
            add("stop-timeout", &seconds.to_string());
        }
        for (name, value) in &self.labels {
            add("label", &format!("{name}={value}"));
        }
        for (name, values) in [("group-add", &self.group_add), ("dns", &self.dns), ("dns-search", &self.dns_search), ("dns-option", &self.dns_option), ("cap-drop", &self.cap_drop), ("expose", &self.expose)] {
            for value in values {
                add(name, value);
            }
        }
        for (name, address) in self.add_host.iter().filter_map(|entry| split_host(entry)) {
            add("add-host", &format!("{name}:{address}"));
        }
        if let Some(health) = &self.health {
            add("health-cmd", &health.command);
            for (name, seconds) in [("health-interval", health.interval), ("health-timeout", health.timeout), ("health-start-period", health.start_period)] {
                if seconds > 0 {
                    add(name, &format!("{seconds}s"));
                }
            }
            if health.retries > 0 {
                add("health-retries", &health.retries.to_string());
            }
            if health.start_interval > 0 {
                // Podman has no start interval of its own: its startup check runs the same
                // command that often until it passes once, then the normal one takes over.
                add("health-startup-cmd", &health.command);
                add("health-startup-interval", &format!("{}s", health.start_interval));
            }
        }
        if self.no_healthcheck {
            add("no-healthcheck", "true");
        }
        if self.memory_reservation > 0 {
            add("memory-reservation", &format!("{}m", self.memory_reservation));
        }
        for (name, value) in &self.sysctls {
            add("sysctl", &format!("{name}={value}"));
        }
        Ok(out)
    }

    /// [`flags`](Self::flags) for a container with this memory cap. Where the PC can't hold
    /// limits (`Watched`) the reservation is left out like the caps are: the start would fail.
    pub fn flags_within(&self, memory_mb: u64, level: CapsLevel) -> Result<Vec<String>, String> {
        self.check_memory(memory_mb)?;
        let mut out = self.flags()?;
        if level == CapsLevel::Watched {
            out.retain(|flag| !flag.starts_with("--memory-reservation="));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn options(page: Value) -> RunOptions {
        RunOptions::from_page(&page).unwrap()
    }

    fn refused(page: Value) -> String {
        RunOptions::from_page(&page).expect_err("should be refused")
    }

    #[test]
    fn each_option_gives_its_flag() {
        for (page, flags) in [
            (json!({"entrypoint": ["/bin/app", "a b"]}), vec![r#"--entrypoint=["/bin/app","a b"]"#]),
            (json!({"entrypoint": []}), vec!["--entrypoint="]),
            (json!({"user": "1000:1000"}), vec!["--user=1000:1000"]),
            (json!({"group_add": ["video", "44"]}), vec!["--group-add=video", "--group-add=44"]),
            (json!({"hostname": "db-1"}), vec!["--hostname=db-1"]),
            (json!({"init": true}), vec!["--init=true"]),
            (json!({"read_only": true}), vec!["--read-only=true"]),
            (json!({"tmpfs": [{"path": "/tmp", "size": 64}, {"path": "/run"}]}), vec!["--tmpfs=/tmp:size=64m", "--tmpfs=/run:size=64m"]),
            (json!({"shm_size": 256}), vec!["--shm-size=256m"]),
            (json!({"ulimits": [{"name": "nofile", "soft": 1024, "hard": 65536}]}), vec!["--ulimit=nofile=1024:65536"]),
            (json!({"stop_signal": "SIGQUIT"}), vec!["--stop-signal=SIGQUIT"]),
            (json!({"stop_timeout": 0}), vec!["--stop-timeout=0"]),
            (json!({"labels": {"team": "a=b"}}), vec!["--label=team=a=b"]),
            (json!({"dns": ["1.1.1.1"]}), vec!["--dns=1.1.1.1"]),
            (json!({"dns_search": ["example.com"]}), vec!["--dns-search=example.com"]),
            (json!({"dns_option": ["ndots:2"]}), vec!["--dns-option=ndots:2"]),
            (json!({"add_host": ["db:10.0.0.5", "v6=[::1]"]}), vec!["--add-host=db:10.0.0.5", "--add-host=v6:::1"]),
            (
                json!({"health": {"command": "curl -f localhost", "interval": 30, "timeout": 5, "retries": 3, "start_period": 10, "start_interval": 2}}),
                vec![
                    "--health-cmd=curl -f localhost",
                    "--health-interval=30s",
                    "--health-timeout=5s",
                    "--health-start-period=10s",
                    "--health-retries=3",
                    "--health-startup-cmd=curl -f localhost",
                    "--health-startup-interval=2s",
                ],
            ),
            (json!({"no_healthcheck": true}), vec!["--no-healthcheck=true"]),
            (json!({"cap_drop": ["ALL"]}), vec!["--cap-drop=ALL"]),
            (json!({"memory_reservation": 128}), vec!["--memory-reservation=128m"]),
            (json!({"tty": true, "stdin_open": true}), vec!["--tty=true", "--interactive=true"]),
            (json!({"remove_after": true}), vec!["--rm=true"]),
            (json!({"expose": ["80", "53/udp"]}), vec!["--expose=80", "--expose=53/udp"]),
            (json!({"sysctls": {"net.core.somaxconn": "1024"}}), vec!["--sysctl=net.core.somaxconn=1024"]),
        ] {
            assert_eq!(options(page.clone()).flags().unwrap(), flags, "{page}");
        }
        let here = super::super::registry::host_platform();
        assert_eq!(options(json!({"platform": here})).flags().unwrap(), vec![format!("--platform={here}")]);
        assert!(RunOptions::default().flags().unwrap().is_empty());
    }

    #[test]
    fn the_dangerous_flags_have_no_field() {
        for name in [
            "privileged", "cap_add", "security_opt", "device", "devices", "device_cgroup_rule", "network", "pid", "ipc", "uts", "userns",
            "cgroupns", "cgroup_parent", "runtime", "use_api_socket", "oom_kill_disable", "oom_score_adj", "volume_driver", "gpus",
        ] {
            assert!(refused(json!({name: "x"})).contains(name), "{name}");
        }
    }

    #[test]
    fn an_old_saved_spec_still_loads() {
        assert_eq!(serde_json::from_value::<RunOptions>(json!({})).unwrap(), RunOptions::default());
        // The one field the first version had, and a health check saved without its newer times.
        let old: RunOptions = serde_json::from_value(json!({"hostname": "db", "health": {"command": "true"}})).unwrap();
        assert_eq!((old.hostname.as_str(), old.health.unwrap().interval), ("db", 0));
        let full = options(json!({"user": "app", "tmpfs": [{"path": "/tmp"}], "labels": {"a": "b"}}));
        assert_eq!(serde_json::from_value::<RunOptions>(serde_json::to_value(&full).unwrap()).unwrap(), full);
    }

    #[test]
    fn tmpfs_and_shm_stay_in_the_memory_cap() {
        let o = options(json!({"tmpfs": [{"path": "/tmp", "size": 200}, {"path": "/cache"}], "shm_size": 256}));
        assert!(o.flags_within(520, CapsLevel::Each).is_ok(), "200 + the default 64 + 256");
        assert!(o.flags_within(519, CapsLevel::Each).unwrap_err().contains("520 MB"));
        assert!(refused(json!({"shm_size": 1025})).contains("1024"));
        let huge = options(json!({"tmpfs": [{"path": "/a", "size": u64::MAX}, {"path": "/b", "size": 9}]}));
        assert!(huge.check_memory(1024).is_err(), "sizes never wrap around");
        let reserve = options(json!({"memory_reservation": 512}));
        assert!(reserve.flags_within(256, CapsLevel::Each).is_err());
        assert!(reserve.flags_within(1024, CapsLevel::Watched).unwrap().is_empty(), "no cgroup flag on a watched PC");
    }

    #[test]
    fn rm_and_restart_exclude_each_other() {
        let o = options(json!({"remove_after": true}));
        assert!(o.check_restart("always").is_err());
        assert!(o.check_restart("no").is_ok() && o.check_restart("").is_ok());
        assert!(RunOptions::default().check_restart("always").is_ok());
    }

    #[test]
    fn host_gateway_is_refused() {
        for entry in ["host.docker.internal:host-gateway", "pc=host-gateway"] {
            assert!(refused(json!({"add_host": [entry]})).contains("open this PC"), "{entry}");
        }
    }

    #[test]
    fn a_wrong_value_is_refused_with_its_name() {
        for (page, says) in [
            (json!({"user": "a b"}), "User"),
            (json!({"user": "1000:"}), "User"),
            (json!({"group_add": ["keep-groups"]}), "keep-groups"),
            (json!({"hostname": "-x"}), "host name"),
            (json!({"tmpfs": [{"path": "/tmp:exec"}]}), "Memory folder"),
            (json!({"tmpfs": [{"path": "/a/../b"}]}), "Memory folder"),
            (json!({"ulimits": [{"name": "memlock", "soft": 1, "hard": 1}]}), "memlock"),
            (json!({"ulimits": [{"name": "nproc", "soft": 1, "hard": 99999}]}), "nproc"),
            (json!({"stop_signal": "SIGNOPE"}), "stop signal"),
            (json!({"stop_timeout": 121}), "120"),
            (json!({"dns": ["none"]}), "DNS"),
            (json!({"cap_drop": ["NET RAW"]}), "capability"),
            (json!({"expose": ["90-80"]}), "Exposed port"),
            (json!({"sysctls": {"kernel.msgmax": "1"}}), "kernel.msgmax"),
            (json!({"sysctls": {"net.core.rmem_max": "1"}}), "net.core.rmem_max"),
            (json!({"platform": "linux/riscv64"}), "emulation"),
            (json!({"health": {"command": "x"}, "no_healthcheck": true}), "Choose one"),
            (json!({"entrypoint": ["a\nb"]}), "Entry point"),
        ] {
            let why = refused(page.clone());
            assert!(why.contains(says), "{page}: {why}");
        }
    }

    #[test]
    fn reserved_labels_are_the_compose_rules_ones() {
        let compose = |name: &str| {
            let model = json!({"name": "p", "services": {"web": {"image": "nginx", "labels": {name: "x"}}}});
            super::super::stack_check::check_compose(&model, std::path::Path::new("."), &[]).is_err()
        };
        for prefix in RESERVED_LABELS {
            let name = format!("{prefix}x");
            assert!(compose(&name), "{name}");
            assert!(refused(json!({"labels": {name.as_str(): "x"}})).contains("reserved"), "{name}");
        }
        assert!(!compose("team"));
    }
}
