use super::*;
use std::sync::atomic::AtomicU32;
use std::sync::Arc;

const GB: u64 = 1024 * 1024 * 1024;

fn facts(os: Os, arch: Arch, memory_gb: u64) -> Facts {
    let windows = os == Os::Windows;
    Facts { target: Some(Target { os, arch }), memory_bytes: memory_gb * GB, wsl_reason: None, wsl_version: windows.then_some((2, 7, 5)) }
}

#[derive(Default)]
struct Fake {
    small: bool,
    old_wsl: bool,
    arm: bool,
    shows_drives: bool,
    no_bridge: bool,
    made: AtomicBool,
    creates: AtomicU32,
    starts: AtomicU32,
    stops: AtomicU32,
    removes: AtomicU32,
    tool_calls: AtomicU32,
    rootless_refusal: Option<String>,
    pvcs: String,
    pvc_fails: bool,
    /// What `kubectl get pods|events -A -o json` answers.
    pods: String,
    events: String,
    /// What `kubectl get deployments,services,nodes -A -o json` answers.
    objects: String,
    /// The project's network rule; None is open.
    rule: Mutex<Option<BuildNetwork>>,
    calls: Mutex<Vec<Vec<String>>>,
    saved: Mutex<Vec<PathBuf>>,
    /// The clusters kind has in the machine: they outlive a `ClusterMachine` (a restart).
    kind_clusters: Mutex<Vec<String>>,
    /// How many nodes are chosen (0 is one), and the clusters' budget (0 is the machine's).
    nodes: AtomicU32,
    budget: std::sync::atomic::AtomicU64,
    /// The nodes each `kind create` made (a cluster not in here has its control plane), and
    /// those that are stopped.
    node_names: Mutex<BTreeMap<String, Vec<String>>>,
    down: Mutex<std::collections::BTreeSet<String>>,
    /// What the machine's /proc/meminfo says; empty is a 4 GB machine.
    meminfo: Mutex<String>,
    /// How many `kubectl wait` calls find no API yet.
    api_down: AtomicU32,
    /// `kind create` fails (after making a half cluster, as kind can).
    create_fails: bool,
    /// How many `limit_node` calls fail before one works.
    cap_fails: AtomicU32,
    /// How many stops of a node fail before one works, and with what words.
    stop_fails: AtomicU32,
    stop_words: Mutex<String>,
    /// How many `kind create` calls fail on the stale aardvark-dns bind before one works.
    dns_fails: AtomicU32,
    /// The home-network block doesn't load in a node.
    lan_fails: AtomicBool,
    /// What the kind network's inspect prints; empty is podman's usual pair.
    subnets: Mutex<String>,
    /// The containers that run in the machine (`podman ps -q`).
    nodes_up: Mutex<String>,
    /// How long a stop takes (ms), whether one runs, and whether a start came in the middle.
    stop_ms: u64,
    stopping: AtomicBool,
    started_mid_stop: AtomicBool,
    /// How long a `kind create` takes (ms), and how many ran at once at most.
    create_ms: u64,
    creating: AtomicU32,
    most_creating: AtomicU32,
    /// The project's list of allowed images (empty is none), the images it was asked for, and
    /// what a dry run prints.
    images: Vec<&'static str>,
    asked: Mutex<Vec<String>>,
    dry_run: String,
    /// What `helm get manifest` prints, by its revision (0 is the one that runs).
    manifests: Vec<&'static str>,
    /// The nodes come up with the machine, as with a restart policy.
    nodes_come_up: AtomicBool,
    /// What each file held that `kubectl delete -f` was given.
    deleted: Mutex<Vec<String>>,
}

impl Fake {
    fn touched(&self) -> u32 {
        [&self.tool_calls, &self.creates, &self.starts, &self.stops, &self.removes].iter().map(|n| n.load(Ordering::SeqCst)).sum()
    }
}

impl Host for Arc<Fake> {
    fn network(&self, _owner: &OwnerKey) -> BuildNetwork {
        self.rule.lock().unwrap().clone().unwrap_or(BuildNetwork::Open)
    }
    async fn has_image_list(&self, _owner: &OwnerKey) -> bool {
        !self.images.is_empty()
    }
    /// No test looks a name up.
    async fn leads_home(&self, link: &str) -> bool {
        link.contains("://10.")
    }
    async fn listed(&self, _owner: &OwnerKey, image: &str) -> Result<(), String> {
        self.asked.lock().unwrap().push(image.into());
        if self.images.contains(&image) { Ok(()) } else { Err(format!("{image} is not on the list. See Allowed images.")) }
    }
    fn config(&self, _owner: &OwnerKey) -> Config {
        Config { image: format!("{}@sha256:abc", kind::NODE_IMAGE), nodes: self.nodes.load(Ordering::SeqCst).max(1) }
    }
    fn budget_mb(&self) -> u64 {
        Some(self.budget.load(Ordering::SeqCst)).filter(|mb| *mb > 0).unwrap_or(u64::from(MEMORY_MB))
    }
    async fn facts(&self) -> Facts {
        let mut facts = facts(Os::Windows, if self.arm { Arch::Arm64 } else { Arch::X64 }, if self.small { 4 } else { 16 });
        if self.old_wsl {
            facts.wsl_version = Some((2, 5, 7));
        }
        facts
    }
    async fn prepare(&self) -> Result<(), String> {
        self.rootless_refusal.clone().map_or(Ok(()), Err)
    }
    async fn tool(&self, exe: &Path, args: &[String], _seconds: u64) -> Result<String, String> {
        let mut call = vec![exe.to_string_lossy().into_owned()];
        call.extend(args.iter().cloned());
        self.calls.lock().unwrap().push(call);
        let named = || args.iter().position(|a| a == "--name").map(|at| args[at + 1].clone()).unwrap_or_default();
        if args.starts_with(&["create".into(), "cluster".into()]) || args.starts_with(&["export".into(), "kubeconfig".into()]) {
            let at = args.iter().position(|a| a == "--kubeconfig").unwrap() + 1;
            std::fs::write(&args[at], "apiVersion: v1\n").unwrap();
        }
        if args.starts_with(&["create".into(), "cluster".into()]) && self.create_ms > 0 {
            let now = self.creating.fetch_add(1, Ordering::SeqCst) + 1;
            self.most_creating.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(self.create_ms)).await;
            self.creating.fetch_sub(1, Ordering::SeqCst);
        }
        if args.starts_with(&["create".into(), "cluster".into()]) {
            self.kind_clusters.lock().unwrap().push(named());
            let config = std::fs::read_to_string(&args[args.iter().position(|a| a == "--config").unwrap() + 1]).unwrap();
            let names = (0..config.matches("- role: ").count()).map(|at| match at {
                0 => format!("{}-control-plane", named()),
                1 => format!("{}-worker", named()),
                _ => format!("{}-worker{at}", named()),
            });
            self.node_names.lock().unwrap().insert(named(), names.collect());
            if self.dns_fails.load(Ordering::SeqCst) > 0 {
                self.dns_fails.fetch_sub(1, Ordering::SeqCst);
                return Err("ERROR: failed to create cluster: command \"podman run --network kind ...\" failed: netavark: aardvark-dns failed to start: Error from child process\nError starting server failed to bind udp listener on [fc00:f853:ccd:e793::1]:53: IO error: Address already in use (os error 98)".into());
            }
            if self.create_fails {
                return Err("ERROR: failed to create cluster: node never became ready".into());
            }
        }
        if args.starts_with(&["delete".into(), "cluster".into()]) {
            let name = named();
            self.kind_clusters.lock().unwrap().retain(|c| *c != name);
        }
        if args.first().is_some_and(|a| a == "wait") && self.api_down.load(Ordering::SeqCst) > 0 {
            self.api_down.fetch_sub(1, Ordering::SeqCst);
            return Err("The connection to the server 127.0.0.1:59844 was refused".into());
        }
        if args.starts_with(&["get".into(), "clusters".into()]) {
            return Ok(self.kind_clusters.lock().unwrap().join("\n"));
        }
        if args.iter().any(|a| a.starts_with("--dry-run=")) {
            return Ok(self.dry_run.clone());
        }
        if args.len() > 4 && args[2..4] == ["get", "manifest"] {
            let revision = args.iter().position(|a| a == "--revision").map_or(0, |at| args[at + 1].parse::<usize>().unwrap());
            return self.manifests.get(revision).map(|text| text.to_string()).ok_or_else(|| "Error: release: not found".into());
        }
        if args.len() > 4 && args[2..4] == ["get", "hooks"] {
            return Ok(String::new());
        }
        if args.len() > 4 && args[2..4] == ["delete", "-f"] {
            self.deleted.lock().unwrap().push(std::fs::read_to_string(&args[4]).unwrap());
        }
        // Asked whether one claim is there.
        if args.iter().any(|a| a == "--ignore-not-found") {
            return if self.pvc_fails { Err("connection refused".into()) } else { Ok(self.pvcs.clone()) };
        }
        if args.starts_with(&["get".into(), "pvc".into()]) {
            return if self.pvc_fails { Err("connection refused".into()) } else { Ok(self.pvcs.clone()) };
        }
        if args.starts_with(&["get".into(), "pods".into()]) {
            return Ok(self.pods.clone());
        }
        if args.starts_with(&["get".into(), "events".into()]) {
            return Ok(self.events.clone());
        }
        if args.starts_with(&["get".into(), "deployments,services,nodes".into()]) {
            return Ok(self.objects.clone());
        }
        Ok(String::new())
    }
    async fn save_image(&self, image: &str, dest: &Path) -> Result<(), String> {
        std::fs::write(dest, image).unwrap();
        self.saved.lock().unwrap().push(dest.to_path_buf());
        Ok(())
    }
    async fn limit_node(&self, node: &str, share: Budget) -> Result<(), String> {
        self.calls.lock().unwrap().push(rootless::node_cap_args(node, share));
        if self.cap_fails.load(Ordering::SeqCst) > 0 {
            self.cap_fails.fetch_sub(1, Ordering::SeqCst);
            return Err("Error: cgroup v2 memory controller not delegated".into());
        }
        Ok(())
    }
    async fn node(&self, verb: &str, node: &str) -> Result<(), String> {
        self.calls.lock().unwrap().push(vec!["node".into(), verb.into(), node.into()]);
        if verb == "stop" {
            if self.stop_fails.load(Ordering::SeqCst) > 0 {
                self.stop_fails.fetch_sub(1, Ordering::SeqCst);
                return Err(self.stop_words.lock().unwrap().clone());
            }
            self.down.lock().unwrap().insert(node.into());
        } else {
            self.down.lock().unwrap().remove(node);
        }
        Ok(())
    }
    async fn network_rm(&self, network: &str) -> Result<(), String> {
        self.calls.lock().unwrap().push(vec!["network".into(), "rm".into(), network.into()]);
        Ok(())
    }
    async fn tools(&self) -> Result<kind::Tools, String> {
        self.tool_calls.fetch_add(1, Ordering::SeqCst);
        Ok(kind::Tools { kind: "kind.exe".into(), kubectl: "kubectl.exe".into(), helm: "helm.exe".into() })
    }
    fn name(&self) -> String {
        "uefn-ducky-1a2b3c4d-k8s".into()
    }
    async fn exists(&self) -> bool {
        self.made.load(Ordering::SeqCst)
    }
    async fn create(&self) -> Result<(), String> {
        self.creates.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(50)).await;
        self.made.store(true, Ordering::SeqCst);
        Ok(())
    }
    async fn start(&self) -> Result<(), String> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        self.started_mid_stop.fetch_or(self.stopping.load(Ordering::SeqCst), Ordering::SeqCst);
        if self.nodes_come_up.load(Ordering::SeqCst) {
            self.down.lock().unwrap().clear();
        }
        Ok(())
    }
    async fn stop(&self) -> Result<(), String> {
        self.stops.fetch_add(1, Ordering::SeqCst);
        self.stopping.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(self.stop_ms)).await;
        self.stopping.store(false, Ordering::SeqCst);
        Ok(())
    }
    async fn remove(&self) -> Result<(), String> {
        self.removes.fetch_add(1, Ordering::SeqCst);
        self.made.store(false, Ordering::SeqCst);
        Ok(())
    }
    async fn bridge_check(&self) -> Result<(), String> {
        if self.no_bridge {
            Err("netavark: nftables: Could not process rule: No such file or directory".into())
        } else {
            Ok(())
        }
    }
    async fn shell(&self, root: bool, script: &str) -> Result<String, String> {
        if script == NODES_UP {
            assert!(root, "kind's nodes are root's containers");
            return Ok(self.nodes_up.lock().unwrap().clone());
        }
        if script == KIND_NODES {
            assert!(root, "kind's nodes are root's containers");
            let (names, down) = (self.node_names.lock().unwrap(), self.down.lock().unwrap());
            let all = self.kind_clusters.lock().unwrap().iter().flat_map(|c| names.get(c).cloned().unwrap_or_else(|| vec![format!("{c}-control-plane")])).collect::<Vec<_>>();
            // Newest first, as Podman lists them.
            return Ok(all.iter().rev().map(|node| format!("{} {node}\n", if down.contains(node) { "exited" } else { "running" })).collect());
        }
        if script == VM_MEMORY {
            let said = self.meminfo.lock().unwrap().clone();
            return Ok(if said.is_empty() { "MemTotal:        3998740 kB\n".into() } else { said });
        }
        if script == KIND_SUBNETS {
            assert!(root, "kind's network is root's");
            let subnets = self.subnets.lock().unwrap().clone();
            return Ok(if subnets.is_empty() { "fc00:f853:ccd:e793::/64 10.89.3.0/24 \n".into() } else { subnets });
        }
        if script.contains("ducky_lan") {
            assert!(root, "kind's nodes are root's containers");
            self.calls.lock().unwrap().push(vec!["lan".into(), script.into()]);
            // As nft lists it; a table that didn't load lists nothing.
            return Ok(if self.lan_fails.load(Ordering::SeqCst) { String::new() } else { windows::node_lan_rules("10.89.3.0/24") });
        }
        if script.starts_with("podman update --restart=no ") {
            assert!(root, "kind's nodes are root's containers");
            self.calls.lock().unwrap().push(vec!["restart".into(), script.into()]);
            return Ok(String::new());
        }
        assert_eq!(script, drive_check_script());
        Ok(if self.shows_drives { format!("{WSL_C}\n{LISTED}\n") } else { format!("{WSL_OWN}\n{LISTED}\n") })
    }
}

fn scratch() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ducky-k8s-{}", crate::api::uuid4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn owner(sandbox: &str) -> OwnerKey {
    OwnerKey::new("b852d893-a587-4e26", sandbox)
}

fn kinds(fake: &Fake, verb: &str) -> Vec<Vec<String>> {
    fake.calls.lock().unwrap().iter().filter(|c| c[0] == "kind.exe" && c.get(1).map(String::as_str) == Some(verb)).cloned().collect()
}

#[test]
fn each_sandbox_gets_its_own_cluster_name() {
    let (a, b) = (cluster_name(&owner("box-1")), cluster_name(&owner("box-2")));
    assert_ne!(a, b);
    assert_eq!(a, cluster_name(&owner("box-1")), "stable across restarts");
    assert!(a.starts_with("ducky-b852d893-a58-") && a.len() + "-control-plane".len() <= 63, "{a}");
    assert!(a.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'));
    assert!(cluster_name(&OwnerKey::new("", "x")).starts_with("ducky-chat-"));
    let config = kind_config(&Config { image: "kindest/node:v1.36.4@sha256:abc".into(), nodes: 3 });
    assert!(config.contains("apiServerAddress: \"127.0.0.1\"") && !config.contains("extraMounts"));
    assert!(config.ends_with("nodes:\n- role: control-plane\n  image: \"kindest/node:v1.36.4@sha256:abc\"\n- role: worker\n  image: \"kindest/node:v1.36.4@sha256:abc\"\n- role: worker\n  image: \"kindest/node:v1.36.4@sha256:abc\"\n"), "{config}");
}

/// A machine whose next cluster gets `nodes` nodes.
fn with_nodes(nodes: u32) -> (Arc<Fake>, ClusterMachine<Arc<Fake>>) {
    let fake = Arc::new(Fake { nodes: AtomicU32::new(nodes), ..Fake::default() });
    (fake.clone(), ClusterMachine::with_dir(fake, scratch()))
}

#[test]
fn podmans_list_is_read_as_nodes_of_their_clusters() {
    let there = kind_nodes("running ducky-a-1-worker2\nexited ducky-b-2-control-plane\nrunning ducky-a-1-worker\nrunning ducky-a-1-control-plane\nrunning my-worker-box\n\n");
    assert_eq!(nodes_of(&there, "ducky-a-1"), ["ducky-a-1-control-plane", "ducky-a-1-worker", "ducky-a-1-worker2"]);
    assert_eq!((there.len(), there[3].up, there[3].cluster.as_str()), (4, false, "ducky-b-2"));
}

#[tokio::test]
async fn the_budget_is_split() {
    for nodes in 1..=cluster_options::MAX_NODES {
        let names = (0..nodes).map(|at| if at == 0 { "c-control-plane".to_string() } else { format!("c-worker{at}") });
        assert_eq!(names.map(|name| node_share(&name).memory_mb).sum::<u64>(), cluster_share(nodes).memory_mb, "{nodes}");
        assert!(cluster_share(nodes).memory_mb <= u64::from(MEMORY_MB) && cluster_share(nodes).cpus <= CPUS);
    }
    assert_eq!(cluster_share(1), CLUSTER_SHARE);
    let (fake, machine) = with_nodes(3);
    let answer = machine.start_cluster(&owner("box-1")).await;
    assert_eq!((&answer["ok"], &answer["nodes"], &answer["memory_mb"], &answer["cpus"]), (&json!(true), &json!(3), &json!(4096), &json!(2)), "{answer}");
    let cluster = cluster_name(&owner("box-1"));
    let capped: Vec<(String, String)> = fake.calls.lock().unwrap().iter().filter(|c| c[0] == "update").map(|c| (c[2].clone(), c.last().unwrap().clone())).collect();
    let part = |mb: &str, node: &str| (mb.to_string(), format!("{cluster}-{node}"));
    assert_eq!(capped, [part("2048m", "control-plane"), part("1024m", "worker"), part("1024m", "worker2")]);
    assert_eq!(blocked(&fake).len(), 3, "each node is closed to the home network");
    // Checked before the start: beside it nothing fits, and it doesn't fit beside another.
    let second = machine.start_cluster(&owner("box-2")).await;
    assert!(second["refused"] == true && second["error"].as_str().unwrap().contains("0 MB of the clusters' 4096 MB are free"), "{second}");
    let (fake, machine) = with_nodes(1);
    machine.start_cluster(&owner("box-1")).await;
    fake.nodes.store(2, Ordering::SeqCst);
    let error = machine.start_cluster(&owner("box-2")).await["error"].as_str().unwrap().to_string();
    assert!(error.contains("2 node(s) needs 3072 MB") && error.contains("Up to 1 node(s) fit") && error.contains(&cluster), "{error}");
    assert_eq!(kinds(&fake, "create").len(), 1);
    // The person's budget and a machine smaller than 4 GB count too.
    let (fake, machine) = with_nodes(3);
    fake.budget.store(3072, Ordering::SeqCst);
    assert!(machine.start_cluster(&owner("box-1")).await["error"].as_str().unwrap().contains("Up to 2 node(s) fit"));
    fake.budget.store(0, Ordering::SeqCst);
    for said in ["MemTotal: 2032112 kB", "no such file"] {
        *fake.meminfo.lock().unwrap() = said.into();
        assert!(machine.start_cluster(&owner("box-1")).await["error"].as_str().unwrap().contains("1 node fits"), "{said}");
    }
    assert!(kinds(&fake, "create").is_empty() && machine.registry().is_empty());
    fake.nodes.store(1, Ordering::SeqCst);
    assert_eq!(machine.start_cluster(&owner("box-1")).await["ok"], true, "one node starts there as before");
}

#[tokio::test]
async fn three_nodes_are_one_row() {
    let (fake, machine) = with_nodes(3);
    machine.start_cluster(&owner("box-1")).await;
    let cluster = cluster_name(&owner("box-1"));
    assert_eq!(machine.clusters(), [(cluster.clone(), owner("box-1"), true)]);
    let again = machine.start_cluster(&owner("box-1")).await;
    assert_eq!((&again["already"], &again["nodes"], &again["memory_mb"]), (&json!(true), &json!(3), &json!(4096)));
    // After a restart all three come back, whatever is chosen by then, and it is one row still.
    fake.nodes.store(1, Ordering::SeqCst);
    let after = ClusterMachine::with_dir(fake.clone(), machine.kube_dir.clone());
    let back = after.start_cluster(&owner("box-1")).await;
    assert_eq!((&back["adopted"], &back["nodes"]), (&json!(true), &json!(3)), "{back}");
    assert_eq!((nodes(&fake, "start"), blocked(&fake).len(), after.clusters().len()), (3, 6, 1));
}

#[tokio::test]
async fn a_node_that_fails_takes_the_whole_cluster_down() {
    let (fake, machine) = with_nodes(3);
    machine.start_cluster(&owner("box-1")).await;
    fake.cap_fails.store(2, Ordering::SeqCst);
    let after = ClusterMachine::with_dir(fake.clone(), machine.kube_dir.clone());
    let answer = after.start_cluster(&owner("box-1")).await;
    assert!(answer["error"].as_str().unwrap().contains("Its data is kept"), "{answer}");
    assert_eq!((nodes(&fake, "stop"), kinds(&fake, "delete").len()), (3, 0));
    // A new cluster with a node Ducky can't find would have one that is open and unlimited.
    let missing = machine.hold_new("ducky-x", 2).await.unwrap_err();
    assert!(missing.contains("0 of 2"), "{missing}");
}

#[tokio::test]
async fn the_kubeconfig_stays_in_duckys_data_folder() {
    let fake = Arc::new(Fake::default());
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    let answer = machine.start_cluster(&owner("box-1")).await;
    assert_eq!(answer["ok"], true, "{answer}");
    let kubeconfig = machine.kubeconfig(&cluster_name(&owner("box-1")));
    assert!(kubeconfig.is_file());
    assert!(!answer.to_string().contains(".kubeconfig"), "the answer never hands out the kubeconfig: {answer}");
    assert_eq!((answer["memory_mb"].as_u64(), answer["api"].as_str()), (Some(2048), Some("127.0.0.1")));
    let create = &kinds(&fake, "create")[0];
    let config = std::fs::read_to_string(&create[create.iter().position(|word| word == "--config").unwrap() + 1]).unwrap();
    assert!(config.contains(kind::NODE_IMAGE) && create.contains(&kubeconfig.to_string_lossy().into_owned()));
    assert!(fake.calls.lock().unwrap().iter().any(|c| c[0] == "update" && c.contains(&"2048m".to_string())), "the node is held to its share");
    let default = ClusterMachine::new(Arc::new(Fake::default())).kubeconfig("ducky-x");
    assert!(default.starts_with(crate::app_data_dir().join("k8s")));
    assert!(!super::super::super::paths::is_inside(&default, &super::super::super::paths::root()), "never in a sandbox");
}

#[tokio::test]
async fn two_backends_bring_their_clusters_up_one_at_a_time() {
    // Mac vm-x64-cluster: each live case's backend started a kind cluster in the one cluster
    // VM at the same moment, and every kubeadm init timed out.
    let fake = Arc::new(Fake { create_ms: 150, ..Fake::default() });
    let lock = scratch().join("cluster-start.lock");
    let backend = || ClusterMachine { start_lock: lock.clone(), ..ClusterMachine::with_dir(fake.clone(), scratch()) };
    let (a, b) = (backend(), backend());
    let (first, second) = (owner("box-1"), owner("box-2"));
    let (one, two) = tokio::join!(a.start_cluster(&first), b.start_cluster(&second));
    assert_eq!((one["ok"].clone(), two["ok"].clone()), (json!(true), json!(true)), "{one} {two}");
    assert_eq!(fake.most_creating.load(Ordering::SeqCst), 1, "one kind create at a time");
    assert_eq!(kinds(&fake, "create").len(), 2);
    // A third backend waits its turn, then sees both and is refused by the limit.
    let third = backend().start_cluster(&owner("box-3")).await;
    assert!(third["error"].as_str().unwrap_or_default().contains("Stop one with sandbox_k8s_stop"), "{third}");
    assert_eq!(kinds(&fake, "create").len(), 2, "no third create");
    // The production lock is one per machine name, outside any one data folder.
    assert!(start_lock("ducky-k8s").starts_with(std::env::temp_dir()) && start_lock("ducky-k8s").ends_with("ducky-k8s.lock"));
}

#[tokio::test]
async fn at_most_two_clusters_run() {
    let fake = Arc::new(Fake::default());
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    for sandbox in ["box-1", "box-2"] {
        assert_eq!(machine.start_cluster(&owner(sandbox)).await["ok"], true);
    }
    let again = machine.start_cluster(&owner("box-1")).await;
    assert_eq!((again["ok"].clone(), again["already"].clone()), (json!(true), json!(true)), "one cluster per sandbox");
    let third = machine.start_cluster(&owner("box-3")).await;
    assert_eq!(third["ok"], false);
    assert!(third["error"].as_str().unwrap().contains("Stop one with sandbox_k8s_stop"));
    assert_eq!(kinds(&fake, "create").len(), 2);
}

fn nodes(fake: &Fake, verb: &str) -> usize {
    fake.calls.lock().unwrap().iter().filter(|c| c[0] == "node" && c[1] == verb).count()
}

#[tokio::test]
async fn after_a_restart_a_start_adopts_the_cluster_and_deletes_nothing() {
    let (fake, dir) = (Arc::new(Fake::default()), scratch());
    let before = ClusterMachine::with_dir(fake.clone(), dir.clone());
    assert_eq!(before.start_cluster(&owner("box-1")).await["ok"], true);
    // Ducky restarts: a new registry, the same machine and data folder.
    let after = ClusterMachine::with_dir(fake.clone(), dir.clone());
    let answer = after.start_cluster(&owner("box-1")).await;
    let cluster = cluster_name(&owner("box-1"));
    assert_eq!((&answer["ok"], &answer["adopted"], &answer["cluster"]), (&json!(true), &json!(true), &json!(cluster)), "{answer}");
    assert_eq!((kinds(&fake, "create").len(), kinds(&fake, "delete").len()), (1, 0), "never made again, never deleted");
    assert_eq!(nodes(&fake, "start"), 1, "its stopped node is started");
    assert!(fake.calls.lock().unwrap().iter().any(|c| c[0] == "kubectl.exe" && c[1..3] == ["wait", "--for=condition=Ready"]), "and waited for");
    assert!(after.kubeconfig(&cluster).is_file());
    // A kubeconfig lost in between is exported again, not a reason to make a new cluster.
    std::fs::remove_file(after.kubeconfig(&cluster)).unwrap();
    let again = ClusterMachine::with_dir(fake.clone(), dir);
    assert_eq!(again.start_cluster(&owner("box-1")).await["adopted"], true);
    assert!(again.kubeconfig(&cluster).is_file());
    assert_eq!((kinds(&fake, "create").len(), kinds(&fake, "export").len()), (1, 2), "written at each start");
}

#[tokio::test]
async fn after_a_restart_a_command_wakes_the_node_once_and_a_gone_cluster_is_none() {
    let (fake, dir, sandbox) = (Arc::new(Fake::default()), scratch(), scratch());
    ClusterMachine::with_dir(fake.clone(), dir.clone()).start_cluster(&owner("box-1")).await;
    let after = ClusterMachine::with_dir(fake.clone(), dir.clone());
    for _ in 0..2 {
        assert_eq!(after.command(&owner("box-1"), "kubectl get pvc", &sandbox).await["ok"], true);
    }
    assert_eq!(nodes(&fake, "start"), 1, "woken on first use only");
    assert_eq!(after.clusters().len(), 1, "registered again");
    // A kubeconfig whose cluster is gone (deleted by hand): no cluster, the leftover removed.
    fake.kind_clusters.lock().unwrap().clear();
    let fresh = ClusterMachine::with_dir(fake.clone(), dir.clone());
    assert_eq!(fresh.command(&owner("box-1"), "kubectl get pods", &sandbox).await["error"], NO_CLUSTER);
    assert!(!fresh.kubeconfig(&cluster_name(&owner("box-1"))).exists());
}

#[tokio::test]
async fn after_a_restart_the_cluster_is_listed_for_its_chat_without_touching_the_machine() {
    let (fake, dir) = (Arc::new(Fake::default()), scratch());
    ClusterMachine::with_dir(fake.clone(), dir.clone()).start_cluster(&owner("box-1")).await;
    let (calls, touched) = (fake.calls.lock().unwrap().len(), fake.touched());
    // Ducky restarts: nothing in memory, the cluster still in the machine.
    let after = ClusterMachine::with_dir(fake.clone(), dir.clone());
    assert_eq!(after.clusters(), [(cluster_name(&owner("box-1")), owner("box-1"), false)], "listed for its chat, not running until used");
    assert_eq!((fake.calls.lock().unwrap().len(), fake.touched()), (calls, touched), "listing starts, runs and creates nothing");
    // A record whose name isn't its owner's cluster name was not made for that owner.
    std::fs::write(dir.join("ducky-x-00000000.owner.json"), r#"{"chat":"b852d893-a587-4e26","sandbox":"box-1"}"#).unwrap();
    assert_eq!(after.clusters().len(), 1);
    // Used again: adopted and listed once, running; stopped: no longer listed.
    assert_eq!(after.start_cluster(&owner("box-1")).await["adopted"], true);
    assert_eq!(after.clusters(), [(cluster_name(&owner("box-1")), owner("box-1"), true)]);
    assert_eq!(after.stop_cluster(&owner("box-1"), Ok(0)).await["ok"], true);
    assert!(after.clusters().is_empty(), "{:?}", after.clusters());
}

fn network_removals(fake: &Fake) -> usize {
    fake.calls.lock().unwrap().iter().filter(|c| c[..2] == ["network", "rm"]).count()
}

#[tokio::test]
async fn a_start_right_after_a_stop_clears_the_stale_dns_and_retries_once() {
    // Alone: this call's half cluster is deleted, the kind network goes, the retry works.
    let fake = Arc::new(Fake { dns_fails: AtomicU32::new(1), ..Fake::default() });
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    let answer = machine.start_cluster(&owner("box-1")).await;
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!((kinds(&fake, "create").len(), kinds(&fake, "delete").len(), network_removals(&fake)), (2, 1, 1));
    assert_eq!(*fake.kind_clusters.lock().unwrap(), [cluster_name(&owner("box-1"))]);
    // Only once: a second bind failure is the answer, not a loop.
    let fake = Arc::new(Fake { dns_fails: AtomicU32::new(2), ..Fake::default() });
    let answer = ClusterMachine::with_dir(fake.clone(), scratch()).start_cluster(&owner("box-1")).await;
    assert_eq!(answer["ok"], false);
    assert!(answer["error"].as_str().unwrap().contains("Address already in use"), "{answer}");
    assert_eq!(kinds(&fake, "create").len(), 2);
    // Another cluster running: the shared network is never removed, and that cluster stays.
    let (fake, dir) = (Arc::new(Fake::default()), scratch());
    let machine = ClusterMachine::with_dir(fake.clone(), dir);
    assert_eq!(machine.start_cluster(&owner("box-1")).await["ok"], true);
    fake.dns_fails.store(1, Ordering::SeqCst);
    assert_eq!(machine.start_cluster(&owner("box-2")).await["ok"], true);
    assert_eq!(network_removals(&fake), 0, "box-1 still uses it");
    let deleted: Vec<String> = kinds(&fake, "delete").iter().map(|c| c[4].clone()).collect();
    assert_eq!(deleted, [cluster_name(&owner("box-2"))], "only the new name's half cluster");
    assert!(fake.kind_clusters.lock().unwrap().contains(&cluster_name(&owner("box-1"))));
}

#[tokio::test]
async fn the_last_clusters_stop_takes_its_network_and_another_stop_leaves_it() {
    let (fake, dir) = (Arc::new(Fake::default()), scratch());
    let machine = ClusterMachine::with_dir(fake.clone(), dir);
    for sandbox in ["box-1", "box-2"] {
        assert_eq!(machine.start_cluster(&owner(sandbox)).await["ok"], true);
    }
    assert_eq!(machine.stop_cluster(&owner("box-1"), Ok(0)).await["ok"], true);
    assert_eq!(network_removals(&fake), 0, "box-2 still runs on it");
    assert_eq!(machine.stop_cluster(&owner("box-2"), Ok(0)).await["ok"], true);
    assert_eq!(network_removals(&fake), 1, "the last one gone: the network and its DNS go");
    assert!(stale_dns("aardvark-dns failed to start: failed to bind udp listener on [fc00::1]:53: IO error: Address already in use"));
    assert!(!stale_dns("Address already in use: 127.0.0.1:6443"));
}

#[tokio::test]
async fn clusters_from_before_a_restart_count_against_the_limit() {
    let (fake, dir) = (Arc::new(Fake::default()), scratch());
    let before = ClusterMachine::with_dir(fake.clone(), dir.clone());
    for sandbox in ["box-1", "box-2"] {
        assert_eq!(before.start_cluster(&owner(sandbox)).await["ok"], true);
    }
    let after = ClusterMachine::with_dir(fake.clone(), dir);
    let third = after.start_cluster(&owner("box-3")).await;
    assert_eq!(third["refused"], true, "{third}");
    assert!(third["error"].as_str().unwrap().contains(&cluster_name(&owner("box-1"))));
    assert_eq!(after.start_cluster(&owner("box-2")).await["adopted"], true, "an existing one is adopted, not counted twice");
    assert_eq!(kinds(&fake, "create").len(), 2);
}

#[tokio::test]
async fn a_failed_create_deletes_only_what_it_made() {
    let (fake, dir) = (Arc::new(Fake::default()), scratch());
    ClusterMachine::with_dir(fake.clone(), dir.clone()).start_cluster(&owner("box-1")).await;
    let failing = Arc::new(Fake { create_fails: true, ..Fake::default() });
    *failing.kind_clusters.lock().unwrap() = fake.kind_clusters.lock().unwrap().clone();
    let machine = ClusterMachine::with_dir(failing.clone(), dir.clone());
    let answer = machine.start_cluster(&owner("box-2")).await;
    assert_eq!(answer["ok"], false, "{answer}");
    let deleted: Vec<String> = kinds(&failing, "delete").iter().map(|c| c[4].clone()).collect();
    assert_eq!(deleted, [cluster_name(&owner("box-2"))], "only the new name");
    assert_eq!(*failing.kind_clusters.lock().unwrap(), [cluster_name(&owner("box-1"))], "box-1's cluster stays");
    assert!(machine.kubeconfig(&cluster_name(&owner("box-1"))).is_file());
    // box-1 itself, after a restart with a failing kind: adopted, `kind create` never runs.
    assert_eq!(machine.start_cluster(&owner("box-1")).await["adopted"], true);
    assert_eq!(kinds(&failing, "create").len(), 1);
}

#[tokio::test]
async fn a_node_that_cant_be_capped_never_runs() {
    // One failure: the retry holds it.
    let fake = Arc::new(Fake { cap_fails: AtomicU32::new(1), ..Fake::default() });
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    let answer = machine.start_cluster(&owner("box-1")).await;
    assert_eq!((&answer["ok"], &answer["memory_capped"]), (&json!(true), &json!(true)), "{answer}");
    // Two: a new cluster is removed, never left running uncapped.
    let fake = Arc::new(Fake { cap_fails: AtomicU32::new(2), ..Fake::default() });
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    let answer = machine.start_cluster(&owner("box-1")).await;
    assert_eq!(answer["ok"], false);
    assert!(answer["error"].as_str().unwrap().contains("memory share"), "{answer}");
    assert_eq!(kinds(&fake, "delete").len(), 1);
    assert!(machine.clusters().is_empty());
    // An adopted one is stopped again, its data kept (no delete).
    let (fake, dir) = (Arc::new(Fake::default()), scratch());
    ClusterMachine::with_dir(fake.clone(), dir.clone()).start_cluster(&owner("box-1")).await;
    fake.cap_fails.store(2, Ordering::SeqCst);
    let answer = ClusterMachine::with_dir(fake.clone(), dir).start_cluster(&owner("box-1")).await;
    assert_eq!(answer["ok"], false, "{answer}");
    assert!(answer["error"].as_str().unwrap().contains("Its data is kept"));
    assert_eq!((nodes(&fake, "stop"), kinds(&fake, "delete").len()), (1, 0));
}

/// The nodes that got the home-network block, in order.
fn blocked(fake: &Fake) -> Vec<String> {
    let calls = fake.calls.lock().unwrap();
    let node = |script: &str| script.split("podman exec -i ").nth(1).and_then(|rest| rest.split(' ').next()).unwrap_or_default().to_string();
    calls.iter().filter(|c| c[0] == "lan").map(|c| node(&c[1])).collect()
}

#[tokio::test]
async fn each_started_node_gets_the_block() {
    let fake = Arc::new(Fake::default());
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    for sandbox in ["box-1", "box-2"] {
        assert_eq!(machine.start_cluster(&owner(sandbox)).await["ok"], true);
    }
    let node = |sandbox: &str| format!("{}-control-plane", cluster_name(&owner(sandbox)));
    assert_eq!(blocked(&fake), [node("box-1"), node("box-2")]);
    let script = fake.calls.lock().unwrap().iter().find(|c| c[0] == "lan").unwrap()[1].clone();
    assert!(!script.contains('\n'), "one line, it crosses ssh: {script}");
    assert!(script.contains("'ip daddr 10.89.3.0/24 accept'") && script.contains("'ip daddr 192.168.0.0/16 reject'"), "the network's own subnet: {script}");
    assert!(script.ends_with(&format!("| podman exec -i {0} nft -f - && podman exec {0} nft list table inet ducky_lan", node("box-1"))), "{script}");
    // Only a real IPv4 subnet goes into the rules.
    assert_eq!(node_subnet("fc00::/64 10.89.7.0/24"), Some("10.89.7.0/24"));
    for bad in ["", "fc00::/64", "10.89.7.0", "0.0.0.0/0", "10.89.7.0/24;reboot", "<no value>"] {
        assert_eq!(node_subnet(bad), None, "{bad}");
    }
}

#[tokio::test]
async fn a_node_without_the_block_is_not_ready() {
    // A new cluster: removed, never left running open.
    let fake = Arc::new(Fake { lan_fails: AtomicBool::new(true), ..Fake::default() });
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    let answer = machine.start_cluster(&owner("box-1")).await;
    assert_eq!(answer["ok"], false);
    assert!(answer["error"].as_str().unwrap().contains("home network (no rule for 10.0.0.0/8"), "{answer}");
    assert_eq!(kinds(&fake, "delete").len(), 1);
    assert!(machine.clusters().is_empty());
    // An unknown subnet is no block either.
    let fake = Arc::new(Fake { subnets: Mutex::new("fc00::/64".into()), ..Fake::default() });
    let answer = ClusterMachine::with_dir(fake.clone(), scratch()).start_cluster(&owner("box-1")).await;
    assert!(answer["error"].as_str().unwrap().contains("subnet of the kind network is unknown"), "{answer}");
    assert!(blocked(&fake).is_empty());
    // One from before a restart: its node is stopped, nothing deleted, and it never got Ready.
    let (fake, dir) = (Arc::new(Fake::default()), scratch());
    ClusterMachine::with_dir(fake.clone(), dir.clone()).start_cluster(&owner("box-1")).await;
    fake.lan_fails.store(true, Ordering::SeqCst);
    let after = ClusterMachine::with_dir(fake.clone(), dir);
    let answer = after.start_cluster(&owner("box-1")).await;
    assert!(answer["ok"] == false && answer["error"].as_str().unwrap().contains("Its data is kept"), "{answer}");
    assert_eq!((nodes(&fake, "stop"), kinds(&fake, "delete").len()), (1, 0));
    assert!(!fake.calls.lock().unwrap().iter().any(|c| c[1] == "wait") && after.registry().is_empty());
}

#[tokio::test]
async fn a_restarted_node_gets_it_again() {
    let (fake, dir, sandbox) = (Arc::new(Fake::default()), scratch(), scratch());
    ClusterMachine::with_dir(fake.clone(), dir.clone()).start_cluster(&owner("box-1")).await;
    let before = fake.calls.lock().unwrap().len();
    // Woken by a command after a restart: the block comes right after the node's start.
    let after = ClusterMachine::with_dir(fake.clone(), dir);
    assert_eq!(after.command(&owner("box-1"), "kubectl get pods", &sandbox).await["ok"], true);
    assert_eq!(blocked(&fake).len(), 2);
    let calls = fake.calls.lock().unwrap()[before..].to_vec();
    let started = calls.iter().position(|c| c[..2] == ["node", "start"]).unwrap();
    assert_eq!(calls[started + 1][0], "lan", "{calls:?}");
}

#[tokio::test]
async fn a_linux_start_asks_the_rootless_check_first() {
    let refusal = "A real cluster needs systemd 252 or newer here, or Ducky's package. Use sandbox_kube_apply.";
    let fake = Arc::new(Fake { rootless_refusal: Some(refusal.into()), ..Fake::default() });
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    let answer = machine.start_cluster(&owner("box-1")).await;
    assert_eq!(answer["error"], refusal);
    assert_eq!(fake.touched(), 0, "nothing downloaded, made or started");
    assert!(fake.calls.lock().unwrap().is_empty());
    assert!(machine.registry().is_empty(), "the slot is given back");
}

/// A Deployment's crash-looping pod, a lone pod not pulled yet, and a system pod.
const PODS: &str = r#"{"items": [
        {"metadata": {"name": "web-7c9d5-x2k", "namespace": "default", "ownerReferences": [{"kind": "ReplicaSet", "name": "web-7c9d5"}]},
         "status": {"phase": "Running", "containerStatuses": [
            {"name": "nginx", "restartCount": 3, "state": {"waiting": {"reason": "CrashLoopBackOff"}}},
            {"name": "sidecar", "restartCount": 0, "state": {"running": {"startedAt": "2026-12-18T10:00:00Z"}}}]}},
        {"metadata": {"name": "job", "namespace": "default"}, "spec": {"containers": [{"name": "busybox"}]}, "status": {"phase": "Pending"}},
        {"metadata": {"name": "coredns-1", "namespace": "kube-system"}, "status": {"phase": "Running"}}
    ]}"#;
const EVENTS: &str = r#"{"items": [
        {"involvedObject": {"kind": "Pod", "name": "web-7c9d5-x2k", "namespace": "default"}, "type": "Normal", "reason": "Pulled", "message": "pulled", "count": 1},
        {"involvedObject": {"kind": "Pod", "name": "web-7c9d5-x2k", "namespace": "default"}, "type": "Warning", "reason": "BackOff", "message": "back-off restarting", "count": 4},
        {"involvedObject": {"kind": "Pod", "name": "other", "namespace": "default"}, "type": "Normal", "reason": "Scheduled", "message": "x", "count": 1}
    ]}"#;

const PVCS: &str = r#"{"items": [
        {"metadata": {"name": "walls-data", "namespace": "default"}, "spec": {"resources": {"requests": {"storage": "1Gi"}}}},
        {"metadata": {"name": "orders", "namespace": "shop"}, "spec": {}},
        {"metadata": {"name": "cache", "namespace": "local-path-storage"}, "spec": {}}
    ]}"#;

#[test]
fn the_overview_groups_pods_under_their_workload_with_containers_and_events() {
    let out = overview_from(PODS, EVENTS, PVCS, "");
    // Kept claims, the cluster's own left out, the size when the claim asks for one.
    assert_eq!(out["claims"], json!([{"namespace": "default", "name": "walls-data", "size": "1Gi"}, {"namespace": "shop", "name": "orders"}]));
    assert_eq!(overview_from(PODS, EVENTS, "", "")["claims"], json!([]));
    assert!(claims_from("persistentvolumeclaim/x", true).is_err(), "unreadable is not none");
    assert_eq!(claims_from(PVCS, true).unwrap().len(), 3, "a stop counts the cluster's own claims too");
    let seven: Vec<Value> = (0..7).map(|i| json!({"namespace": "d", "name": format!("c{i}")})).collect();
    assert_eq!(claim_names(&seven), "d/c0, d/c1, d/c2, d/c3, d/c4, and 2 more");
    assert_eq!((&out["ok"], &out["state"]), (&json!(true), &json!("running")));
    let workloads = out["workloads"].as_array().unwrap();
    assert_eq!(workloads.len(), 2, "the system pod is left out: {out}");
    let web = workloads.iter().find(|w| w["name"] == "web").expect("the Deployment, named without the ReplicaSet hash");
    assert_eq!((&web["kind"], &web["namespace"]), (&json!("Deployment"), &json!("default")));
    let pod = &web["pods"][0];
    assert_eq!((&pod["name"], &pod["state"], &pod["restarts"]), (&json!("web-7c9d5-x2k"), &json!("CrashLoopBackOff"), &json!(3)));
    assert_eq!(pod["containers"], json!([
        {"name": "nginx", "state": "waiting", "reason": "CrashLoopBackOff", "restarts": 3},
        {"name": "sidecar", "state": "running", "reason": null, "restarts": 0}
    ]));
    assert_eq!(pod["events"].as_array().unwrap().iter().map(|e| e["reason"].as_str().unwrap()).collect::<Vec<_>>(), ["BackOff", "Pulled"], "its own events, newest first");
    let job = workloads.iter().find(|w| w["name"] == "job").unwrap();
    assert_eq!(job["kind"], "Pod");
    assert_eq!(job["pods"][0]["state"], "Pending");
    assert_eq!(job["pods"][0]["containers"], json!([{"name": "busybox", "state": "waiting", "reason": null, "restarts": 0}]));
    // Unreadable output: an empty running overview, never a panic.
    assert_eq!(overview_from("not json", "", "not json", "not json")["workloads"], json!([]));
}

/// `web` runs one of two pods, `api` has none (its ReplicaSet can't make them), a node port
/// service, the API's own service, the system's objects, and two nodes.
const OBJECTS: &str = r#"{"items": [
        {"kind": "Deployment", "metadata": {"name": "web", "namespace": "default"}, "spec": {"replicas": 2}, "status": {"readyReplicas": 1, "updatedReplicas": 2}},
        {"kind": "Deployment", "metadata": {"name": "api", "namespace": "shop"}, "spec": {"replicas": 2}, "status": {}},
        {"kind": "Deployment", "metadata": {"name": "coredns", "namespace": "kube-system"}, "spec": {"replicas": 2}, "status": {}},
        {"kind": "Service", "metadata": {"name": "kubernetes", "namespace": "default"}, "spec": {"type": "ClusterIP", "ports": [{"port": 443}]}},
        {"kind": "Service", "metadata": {"name": "web", "namespace": "default"}, "spec": {"type": "NodePort", "ports": [
            {"name": "http", "port": 80, "targetPort": 8080, "protocol": "TCP", "nodePort": 30080}, {"port": 53, "targetPort": "dns", "protocol": "UDP"}]}},
        {"kind": "Service", "metadata": {"name": "kube-dns", "namespace": "kube-system"}, "spec": {"ports": [{"port": 53}]}},
        {"kind": "Node", "metadata": {"name": "d-control-plane", "labels": {"node-role.kubernetes.io/control-plane": ""}},
         "status": {"conditions": [{"type": "MemoryPressure", "status": "False"}, {"type": "Ready", "status": "True", "message": "ok"}], "nodeInfo": {"kubeletVersion": "v1.37.0"}}},
        {"kind": "Node", "metadata": {"name": "d-worker"}, "status": {"conditions": [{"type": "Ready", "status": "False", "message": "cni not ready"}], "nodeInfo": {"kubeletVersion": "v1.37.0"}}}
    ]}"#;

#[test]
fn a_deployment_without_pods_is_listed() {
    let events = r#"{"items": [
            {"involvedObject": {"kind": "ReplicaSet", "name": "api-5f6d", "namespace": "shop"}, "type": "Warning", "reason": "FailedCreate", "message": "exceeded quota", "count": 9},
            {"involvedObject": {"kind": "ReplicaSet", "name": "api-5f6d", "namespace": "default"}, "type": "Warning", "reason": "Other", "message": "another namespace", "count": 1},
            {"involvedObject": {"kind": "Pod", "name": "coredns-1", "namespace": "kube-system"}, "type": "Normal", "reason": "Pulled", "message": "x", "count": 1}
        ]}"#;
    let out = overview_from(PODS, events, "", OBJECTS);
    let workloads = out["workloads"].as_array().unwrap();
    let names: Vec<_> = workloads.iter().map(|w| w["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["job", "web", "api"], "web once, the system's left out");
    let (web, api) = (&workloads[1], &workloads[2]);
    assert_eq!((&web["rollout"], web["pods"].as_array().unwrap().len()), (&json!({"desired": 2, "ready": 1, "updated": 2}), 1));
    assert_eq!((&api["namespace"], &api["kind"], &api["pods"]), (&json!("shop"), &json!("Deployment"), &json!([])));
    assert_eq!(api["rollout"], json!({"desired": 2, "ready": 0, "updated": 0}));
    assert_eq!(api["events"], json!([{"type": "Warning", "reason": "FailedCreate", "message": "exceeded quota", "count": 9}]), "why it has no pod");
    assert!(workloads[0].get("rollout").is_none(), "a lone pod has no rollout");
    let all: Vec<_> = out["events"].as_array().unwrap().iter().map(|e| (e["namespace"].as_str().unwrap(), e["about"].as_str().unwrap())).collect();
    assert_eq!(all, [("default", "ReplicaSet/api-5f6d"), ("shop", "ReplicaSet/api-5f6d")], "newest first, the system's left out");
}

#[test]
fn a_service_shows_its_ports() {
    let out = overview_from(PODS, EVENTS, PVCS, OBJECTS);
    assert_eq!(out["services"], json!([{"namespace": "default", "name": "web", "type": "NodePort", "ports": [
        {"name": "http", "port": 80, "target": 8080, "protocol": "TCP", "node_port": 30080},
        {"name": null, "port": 53, "target": "dns", "protocol": "UDP", "node_port": null}
    ]}]));
    assert_eq!(out["nodes"], json!([
        {"namespace": "", "name": "d-control-plane", "state": "Ready", "reason": null, "role": "control-plane", "version": "v1.37.0"},
        {"namespace": "", "name": "d-worker", "state": "NotReady", "reason": "cni not ready", "role": "worker", "version": "v1.37.0"}
    ]));
    assert_eq!(overview_from(PODS, EVENTS, PVCS, "")["services"], json!([]));
}

#[tokio::test]
async fn the_overview_reads_only_and_says_none_or_stopped_without_a_running_cluster() {
    let fake = Arc::new(Fake { pods: PODS.into(), events: EVENTS.into(), objects: OBJECTS.into(), ..Fake::default() });
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    let chat = owner("box-1").chat;
    // No cluster: an empty overview, nothing asked of the machine.
    assert_eq!(machine.overview(&chat).await, json!({"ok": true, "state": "none", "cluster": null, "workloads": [], "claims": []}));
    assert_eq!(fake.touched(), 0);
    machine.start_cluster(&owner("box-1")).await;
    let cluster = cluster_name(&owner("box-1"));
    let up = machine.overview(&chat).await;
    assert_eq!((&up["state"], &up["cluster"]), (&json!("running"), &json!(cluster)));
    assert_eq!((up["workloads"].as_array().unwrap().len(), up["services"].as_array().unwrap().len(), up["nodes"].as_array().unwrap().len()), (3, 1, 2), "{up}");
    assert!(up.get("objects_error").is_none());
    assert_eq!(fake.calls.lock().unwrap().iter().filter(|c| c[1] == "get" && c[2].contains("services")).count(), 1, "one call for the three kinds");
    let kubeconfig = machine.kubeconfig(&cluster).to_string_lossy().into_owned();
    assert!(fake.calls.lock().unwrap().iter().any(|c| c[1..] == ["get", "pods", "-A", "-o", "json", "--kubeconfig", kubeconfig.as_str()]), "its own cluster's kubeconfig");
    // Another chat sees none of it.
    assert_eq!(machine.overview("another-chat").await["state"], "none");
    // One still being made has no kubeconfig yet: said so, kubectl is not asked.
    let (written, asked) = (std::fs::read(&kubeconfig).unwrap(), fake.calls.lock().unwrap().len());
    std::fs::remove_file(&kubeconfig).unwrap();
    assert_eq!(machine.overview(&chat).await, json!({"ok": true, "state": "starting", "cluster": cluster, "workloads": [], "claims": []}));
    assert_eq!(fake.calls.lock().unwrap().len(), asked);
    std::fs::write(&kubeconfig, written).unwrap();
    // A stopped machine: the cluster is named, no workloads, nothing started.
    machine.stop().await.unwrap();
    let starts = fake.starts.load(Ordering::SeqCst);
    let calls = fake.calls.lock().unwrap().len();
    assert_eq!(machine.overview(&chat).await, json!({"ok": true, "state": "stopped", "cluster": cluster, "workloads": [], "claims": []}));
    assert_eq!((fake.starts.load(Ordering::SeqCst), fake.calls.lock().unwrap().len()), (starts, calls), "a read never wakes the machine");
}

#[tokio::test]
async fn commands_run_scoped_to_their_own_cluster() {
    let (fake, sandbox) = (Arc::new(Fake::default()), scratch());
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    assert_eq!(machine.command(&owner("box-1"), "kubectl get pods", &sandbox).await["error"], NO_CLUSTER);
    machine.start_cluster(&owner("box-1")).await;
    let answer = machine.command(&owner("box-1"), "kubectl get pods -n web", &sandbox).await;
    assert_eq!(answer["ok"], true, "{answer}");
    let kubeconfig = machine.kubeconfig(&cluster_name(&owner("box-1"))).to_string_lossy().into_owned();
    let last = fake.calls.lock().unwrap().last().cloned().unwrap();
    assert_eq!(last, ["kubectl.exe", "--kubeconfig", kubeconfig.as_str(), "get", "pods", "-n", "web"]);
    let before = fake.calls.lock().unwrap().len();
    for bad in ["kubectl get pods --context other", "kubectl port-forward svc/web 80", "kubectl delete pvc data", "kubectl apply -f ../../x.yaml"] {
        assert_eq!(machine.command(&owner("box-1"), bad, &sandbox).await["refused"], true, "{bad}");
    }
    assert_eq!(fake.calls.lock().unwrap().len(), before, "a refused command never runs");
    assert_eq!(machine.command(&owner("box-2"), "kubectl get pods", &sandbox).await["error"], NO_CLUSTER, "another sandbox can't use it");
}

#[tokio::test]
async fn a_closed_project_starts_no_cluster() {
    for (rule, said) in [(BuildNetwork::None, "box-1 allows no network. A cluster needs the open rule."), (BuildNetwork::Helper("gate".into()), "box-1 allows only some addresses. A cluster needs the open rule.")] {
        let fake = Arc::new(Fake { rule: Mutex::new(Some(rule)), ..Fake::default() });
        let machine = ClusterMachine::with_dir(fake.clone(), scratch());
        assert_eq!(machine.start_cluster(&owner("box-1")).await, json!({"ok": false, "refused": true, "error": said}));
        assert_eq!(fake.touched(), 0, "nothing downloaded, made or started");
        assert!(fake.calls.lock().unwrap().is_empty() && machine.registry().is_empty());
    }
}

#[tokio::test]
async fn an_open_project_starts_as_today() {
    let (fake, sandbox) = (Arc::new(Fake { dry_run: EMPTY_RELEASE.into(), ..Fake::default() }), scratch());
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    assert_eq!(machine.start_cluster(&owner("box-1")).await["ok"], true);
    assert_eq!(machine.start_cluster(&owner("box-1")).await["already"], true);
    assert_eq!(kinds(&fake, "create").len(), 1);
    assert_eq!(machine.command(&owner("box-1"), "helm install web ./web", &sandbox).await["ok"], true);
}

#[tokio::test]
async fn a_rule_set_later_names_the_running_cluster() {
    let (fake, sandbox, dir) = (Arc::new(Fake::default()), scratch(), scratch());
    let machine = ClusterMachine::with_dir(fake.clone(), dir.clone());
    machine.start_cluster(&owner("box-1")).await;
    *fake.rule.lock().unwrap() = Some(BuildNetwork::None);
    let cluster = cluster_name(&owner("box-1"));
    let before = fake.calls.lock().unwrap().len();
    let mut answers = vec![machine.start_cluster(&owner("box-1")).await, machine.load_image(&owner("box-1"), "web:1").await];
    for line in ["helm install web ./web", "kubectl apply -f a.yaml", "kubectl exec web -- wget example.test"] {
        answers.push(machine.command(&owner("box-1"), line, &sandbox).await);
    }
    for answer in answers {
        let error = answer["error"].as_str().unwrap_or_default();
        assert!(answer["refused"] == true && error.contains(&cluster) && error.contains("sandbox_k8s_stop"), "{answer}");
    }
    assert_eq!(fake.calls.lock().unwrap().len(), before, "nothing ran");
    // It can still be looked at, emptied and stopped.
    for line in ["kubectl get pods", "kubectl delete deploy web"] {
        assert_eq!(machine.command(&owner("box-1"), line, &sandbox).await["ok"], true, "{line}");
    }
    // After a restart a look doesn't wake it, a stop still works.
    let again = ClusterMachine::with_dir(fake.clone(), dir);
    assert_eq!(again.command(&owner("box-1"), "kubectl get pods", &sandbox).await["refused"], true);
    assert_eq!(again.stop_cluster(&owner("box-1"), Ok(0)).await["ok"], true);
}

#[tokio::test]
async fn an_image_loads_through_a_temp_archive_that_is_deleted() {
    let fake = Arc::new(Fake::default());
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    machine.start_cluster(&owner("box-1")).await;
    let answer = machine.load_image(&owner("box-1"), "web:1").await;
    assert_eq!((answer["ok"].clone(), answer["image"].clone()), (json!(true), json!("ducky-b852d893/web:1")), "{answer}");
    let archive = fake.saved.lock().unwrap()[0].clone();
    assert!(!archive.exists(), "the archive is deleted");
    assert!(!super::super::super::paths::is_inside(&archive, &super::super::super::paths::root()));
    assert_eq!(kinds(&fake, "load")[0][2..4], ["image-archive".to_string(), archive.to_string_lossy().into_owned()]);
    for bad in ["../x", "Web", "a/b", "x:", ""] {
        assert_eq!(machine.load_image(&owner("box-1"), bad).await["refused"], true, "{bad}");
    }
}

#[tokio::test]
async fn an_image_is_on_every_node() {
    let (fake, machine) = with_nodes(3);
    machine.start_cluster(&owner("box-1")).await;
    assert_eq!(machine.load_image(&owner("box-1"), "web:1").await["ok"], true);
    // kind loads into every node of the cluster it is given, unless `--nodes` picks some.
    let load = &kinds(&fake, "load")[0];
    assert_eq!(load[4..], ["--name".to_string(), cluster_name(&owner("box-1"))], "{load:?}");
}

#[tokio::test]
async fn retained_data_keeps_the_cluster() {
    let cases: [(Result<usize, String>, &str, bool, &str); 5] = [
        (Ok(1), r#"{"items": [{"metadata": {"name": "data-db-0", "namespace": "default"}}]}"#, false, "holds 1 PersistentVolumeClaim(s)"),
        (Err("index unreadable".into()), "", false, "can't tell"),
        (Ok(0), r#"{"items": [{"metadata": {"name": "data-db-0", "namespace": "default"}}]}"#, false, "holds 1 PersistentVolumeClaim(s) with data (default/data-db-0)"),
        (Ok(0), "persistentvolumeclaim/data-db-0", false, "couldn't list"),
        (Ok(0), "", true, "couldn't list"),
    ];
    for (retained, pvcs, pvc_fails, said) in cases {
        let fake = Arc::new(Fake { pvcs: pvcs.into(), pvc_fails, ..Fake::default() });
        let machine = ClusterMachine::with_dir(fake.clone(), scratch());
        machine.start_cluster(&owner("box-1")).await;
        let answer = machine.stop_cluster(&owner("box-1"), retained).await;
        assert_eq!(answer["refused"], true, "{said}");
        assert!(answer["error"].as_str().unwrap().contains(said), "{answer}");
        assert_eq!(answer["explain"], STOP_EXPLAINED);
        assert!(kinds(&fake, "delete").is_empty() && machine.kubeconfig(&cluster_name(&owner("box-1"))).is_file());
    }
    let fake = Arc::new(Fake::default());
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    let unknown = machine.stop_cluster(&owner("box-9"), Ok(0)).await;
    assert!(unknown["error"].as_str().unwrap().contains("Nothing was deleted"));
    assert!(fake.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_stopped_cluster_keeps_its_work() {
    let ((fake, machine), sandbox) = (with_nodes(3), scratch());
    let me = owner("box-1");
    let cluster = cluster_name(&me);
    assert_eq!(machine.halt_cluster(&me).await["error"], NO_CLUSTER);
    machine.start_cluster(&me).await;
    // A claim doesn't matter: nothing is deleted.
    let answer = machine.halt_cluster(&me).await;
    assert_eq!((&answer["ok"], &answer["stopped"], &answer["already"]), (&json!(true), &json!(cluster), &json!(false)), "{answer}");
    let stopped: Vec<String> = fake.calls.lock().unwrap().iter().filter(|c| c[..2] == ["node", "stop"]).map(|c| c[2].clone()).collect();
    assert_eq!(stopped, [format!("{cluster}-worker2"), format!("{cluster}-worker"), format!("{cluster}-control-plane")], "every node, the control plane last");
    assert!(kinds(&fake, "delete").is_empty() && machine.kubeconfig(&cluster).is_file());
    // Still listed, not running; the machine may stop when idle.
    assert_eq!(machine.clusters(), [(cluster.clone(), me.clone(), false)]);
    assert_eq!(machine.overview(&me.chat).await, json!({"ok": true, "state": "stopped", "cluster": cluster, "workloads": [], "claims": []}));
    assert!(machine.idle_expired(Instant::now() + IDLE_STOP));
    // Neither a command nor a load starts it again, after a restart of Ducky neither.
    let after = ClusterMachine::with_dir(fake.clone(), machine.kube_dir.clone());
    let touched = fake.touched();
    for it in [&machine, &after] {
        assert_eq!(it.command(&me, "kubectl get pods", &sandbox).await["error"], HALTED);
        assert_eq!(it.load_image(&me, "web:1").await["error"], HALTED);
        assert_eq!(it.halt_cluster(&me).await["already"], true);
    }
    assert_eq!((nodes(&fake, "start"), fake.touched()), (0, touched), "not even the machine");
    // It holds no memory: another one has room meanwhile.
    assert_eq!(machine.start_cluster(&owner("box-2")).await["ok"], true);
    let full = machine.start_cluster(&me).await;
    assert!(full["error"].as_str().unwrap().contains(&cluster_name(&owner("box-2"))), "{full}");
    assert_eq!(machine.halt_cluster(&owner("box-2")).await["ok"], true);
    // Start: the same nodes, closed and capped again, asked until the API answers, and the
    // kubeconfig written again for a port that changed.
    std::fs::write(machine.kubeconfig(&cluster), "server: https://127.0.0.1:1").unwrap();
    fake.api_down.store(3, Ordering::SeqCst);
    let before = blocked(&fake).len();
    let back = after.start_cluster(&me).await;
    assert_eq!((&back["ok"], &back["adopted"], &back["nodes"]), (&json!(true), &json!(true), &json!(3)), "{back}");
    assert_eq!((nodes(&fake, "start"), blocked(&fake).len() - before, fake.api_down.load(Ordering::SeqCst)), (3, 3, 0));
    assert_eq!(std::fs::read_to_string(after.kubeconfig(&cluster)).unwrap(), "apiVersion: v1\n");
    assert_eq!((kinds(&fake, "create").len(), kinds(&fake, "delete").len()), (2, 0), "one create each, nothing deleted");
    assert_eq!(after.command(&me, "kubectl get pods", &sandbox).await["ok"], true);
}

#[tokio::test]
async fn a_node_that_dies_slowly_is_stopped_again() {
    let me = owner("box-1");
    let slow = "podman stop x: Error: given PID did not die within timeout";
    for (fails, words, ok, stops) in [(2, slow, true, 3), (99, slow, false, STOP_TRIES as usize), (1, "Error: no such container", false, 1)] {
        let (fake, machine) = with_nodes(1);
        machine.start_cluster(&me).await;
        *fake.stop_words.lock().unwrap() = words.into();
        fake.stop_fails.store(fails, Ordering::SeqCst);
        let answer = machine.halt_cluster(&me).await;
        assert_eq!((&answer["ok"], nodes(&fake, "stop")), (&json!(ok), stops), "{words}: {answer}");
        assert_eq!(machine.halted(&cluster_name(&me)).await, ok, "only a cluster that is down counts as stopped");
    }
}

#[tokio::test]
async fn a_stopped_cluster_stays_stopped_after_the_vm_starts() {
    let (fake, machine) = with_nodes(2);
    let (me, other) = (owner("box-1"), owner("box-2"));
    machine.start_cluster(&me).await;
    let node = |at: &str| format!("{}-{at}", cluster_name(&me));
    let policies: Vec<String> = fake.calls.lock().unwrap().iter().filter(|c| c[0] == "restart").map(|c| c[1].clone()).collect();
    assert_eq!(policies, [no_restart_script(&node("control-plane")), no_restart_script(&node("worker"))], "no node starts by itself");
    assert_eq!(machine.halt_cluster(&me).await["ok"], true);
    // The machine stops when idle and comes up for another cluster, this one's nodes with it.
    machine.stop().await.unwrap();
    fake.nodes_come_up.store(true, Ordering::SeqCst);
    fake.nodes.store(1, Ordering::SeqCst);
    assert_eq!(machine.start_cluster(&other).await["ok"], true);
    assert_eq!(*fake.down.lock().unwrap(), std::collections::BTreeSet::from([node("control-plane"), node("worker")]), "stopped again, the other one runs");
    assert_eq!(machine.command(&me, "kubectl get pods", &scratch()).await["error"], HALTED);
    // One nobody stopped is left as it came up.
    machine.halt_cluster(&other).await;
    machine.start_cluster(&me).await;
    machine.stop().await.unwrap();
    let stops = nodes(&fake, "stop");
    let after = ClusterMachine::with_dir(fake.clone(), machine.kube_dir.clone());
    assert_eq!(after.ensure().await["ok"], true);
    assert_eq!(nodes(&fake, "stop") - stops, 1, "box-2's node only");
    assert!(fake.down.lock().unwrap().iter().all(|name| name.starts_with(&cluster_name(&other))));
}

/// What a dry run prints for a chart without objects.
const EMPTY_RELEASE: &str = r#"{"name": "web", "namespace": "default", "manifest": ""}"#;

/// The commands that ran against the cluster since `from`, without their kubeconfig.
fn ran(fake: &Fake, from: usize) -> Vec<String> {
    fake.calls.lock().unwrap()[from..].iter().filter(|c| matches!(c[0].as_str(), "kubectl.exe" | "helm.exe")).map(|c| c[3..].join(" ")).collect()
}

#[tokio::test]
async fn an_image_off_the_list_is_refused_in_a_kube_file() {
    let pod = |init: &str| format!(r#"{{"kind": "Pod", "spec": {{"initContainers": [{{"image": "{init}"}}], "containers": [{{"image": "nginx"}}]}}}}"#);
    let fake = Arc::new(Fake { images: vec!["nginx"], dry_run: pod("busybox"), ..Fake::default() });
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    machine.start_cluster(&owner("box-1")).await;
    let from = fake.calls.lock().unwrap().len();
    let no = machine.command(&owner("box-1"), "kubectl apply -f https://example.test/a.yaml", &scratch()).await;
    assert_eq!((&no["refused"], &no["error"]), (&json!(true), &json!("busybox is not on the list. See Allowed images.")), "{no}");
    assert_eq!(ran(&fake, from), ["create -f https://example.test/a.yaml -o json --dry-run=client"], "looked at, never applied");
    // Images that can't be read are no reason to go on.
    let fake = Arc::new(Fake { images: vec!["nginx"], dry_run: "pod/web created".into(), ..Fake::default() });
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    machine.start_cluster(&owner("box-1")).await;
    let no = machine.command(&owner("box-1"), "kubectl create deployment web --image=busybox", &scratch()).await;
    assert!(no["refused"] == true && no["error"].as_str().unwrap().contains("nothing ran"), "{no}");
    // All of them listed: it runs as it was written.
    let fake = Arc::new(Fake { images: vec!["nginx"], dry_run: pod("nginx"), ..Fake::default() });
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    machine.start_cluster(&owner("box-1")).await;
    let from = fake.calls.lock().unwrap().len();
    assert_eq!(machine.command(&owner("box-1"), "kubectl apply -f https://example.test/a.yaml", &scratch()).await["ok"], true);
    assert_eq!(ran(&fake, from).last().unwrap(), "apply -f https://example.test/a.yaml");
}

#[tokio::test]
async fn a_charts_rendered_images_are_checked() {
    let release = json!({
        "name": "web", "namespace": "default",
        "manifest": "---\n# Source: web/templates/web.yaml\nkind: Deployment\nspec:\n  template:\n    spec:\n      containers:\n      - image: \"nginx\"\n---\nkind: Service\n",
        "hooks": [
            {"events": ["pre-install"], "manifest": "kind: Job\nspec:\n  template:\n    spec:\n      containers:\n      - image: migrate:1\n"},
            {"events": ["test"], "manifest": "kind: Pod\nspec:\n  containers:\n  - image: busybox\n"},
        ],
    });
    for (images, ok) in [(vec!["nginx"], false), (vec!["nginx", "migrate:1"], true)] {
        let fake = Arc::new(Fake { images, dry_run: release.to_string(), ..Fake::default() });
        let machine = ClusterMachine::with_dir(fake.clone(), scratch());
        machine.start_cluster(&owner("box-1")).await;
        for line in ["helm install web oci://registry.example/web", "helm upgrade web oci://registry.example/web"] {
            let from = fake.calls.lock().unwrap().len();
            let answer = machine.command(&owner("box-1"), line, &scratch()).await;
            assert_eq!(answer["ok"], ok, "{line}: {answer}");
            assert!(ok || answer["error"].as_str().unwrap().starts_with("migrate:1 is not on the list"), "{answer}");
            // Looked at once more for kept data, an upgrade also at what the release holds.
            let calls = if line.contains("upgrade") { 4 } else { 3 };
            assert_eq!(ran(&fake, from).len(), if ok { calls } else { 1 }, "{line}");
            assert!(ran(&fake, from)[0].ends_with("-o json --dry-run=server"));
        }
        assert!(!fake.asked.lock().unwrap().contains(&"busybox".to_string()), "a test hook runs only for helm test");
    }
}

#[tokio::test]
async fn deleting_by_file_keeps_the_volume_claims() {
    let claim = r#"{"kind": "PersistentVolumeClaim", "metadata": {"name": "data", "namespace": "shop"}}"#;
    let line = "kubectl delete -n shop -f https://example.test/a.yaml --wait=false";
    let fake = Arc::new(Fake { dry_run: format!(r#"{{"kind": "Deployment", "metadata": {{"name": "web"}}}}{claim}"#), ..Fake::default() });
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    machine.start_cluster(&owner("box-1")).await;
    let from = fake.calls.lock().unwrap().len();
    let answer = machine.command(&owner("box-1"), line, &scratch()).await;
    assert_eq!((&answer["ok"], &answer["kept"]), (&json!(true), &json!(["PersistentVolumeClaim shop/data"])), "{answer}");
    assert!(answer["note"].as_str().unwrap().contains("a person does that"), "{answer}");
    let given = fake.deleted.lock().unwrap().clone();
    assert!(given.len() == 1 && given[0].contains("Deployment") && !given[0].contains("PersistentVolumeClaim"), "{given:?}");
    let calls = ran(&fake, from);
    assert!(calls.len() == 2 && calls[1].ends_with("-n shop --wait=false") && !calls[1].contains("example.test"), "{calls:?}");
    assert_eq!(std::fs::read_dir(machine.kube_dir.join("delete")).unwrap().count(), 0, "the file goes");
    // Nothing but kept data, or a file that can't be read: no delete at all.
    for (held, said) in [(claim, "Kept: PersistentVolumeClaim shop/data"), ("error: no", "couldn't be read")] {
        let fake = Arc::new(Fake { dry_run: held.into(), ..Fake::default() });
        let machine = ClusterMachine::with_dir(fake.clone(), scratch());
        machine.start_cluster(&owner("box-1")).await;
        let answer = machine.command(&owner("box-1"), line, &scratch()).await;
        assert!(answer["refused"] == true && answer["error"].as_str().unwrap().contains(said), "{answer}");
        assert!(fake.deleted.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn no_agents_command_deletes_the_data_of_a_release() {
    const PLAIN: &str = "kind: Deployment\nmetadata:\n  name: web\n";
    const CLAIM: &str = "kind: Deployment\nmetadata:\n  name: web\n---\nkind: PersistentVolumeClaim\nmetadata:\n  name: data\n";
    let next = |manifest: &str| json!({"name": "web", "namespace": "shop", "manifest": manifest}).to_string();
    let up = "helm upgrade web oci://registry.example/web -n shop";
    for (line, manifests, dry_run, said) in [
        ("helm uninstall web -n shop", vec![CLAIM], String::new(), Some("/data")),
        ("helm uninstall web -n shop", vec![PLAIN], String::new(), None),
        ("helm uninstall gone", vec![], String::new(), Some("couldn't be read")),
        (up, vec![CLAIM], next(PLAIN), Some("PersistentVolumeClaim shop/data")),
        (up, vec![CLAIM], next(CLAIM), None),
        (up, vec![], next(CLAIM), None),
        (up, vec![CLAIM], "NAME: web".into(), Some("couldn't be read")),
        ("helm upgrade web oci://registry.example/web --force", vec![CLAIM], next(CLAIM), Some("shop/data")),
        ("helm rollback web 1", vec![CLAIM, PLAIN], String::new(), Some("/data")),
        ("helm rollback web 1", vec![CLAIM, CLAIM], String::new(), None),
        ("helm rollback web", vec![CLAIM, CLAIM], String::new(), Some("which revision")),
        ("helm rollback web", vec![PLAIN], String::new(), None),
    ] {
        let fake = Arc::new(Fake { manifests: manifests.clone(), dry_run, ..Fake::default() });
        let machine = ClusterMachine::with_dir(fake.clone(), scratch());
        machine.start_cluster(&owner("box-1")).await;
        let from = fake.calls.lock().unwrap().len();
        let answer = machine.command(&owner("box-1"), line, &scratch()).await;
        let written = line.strip_prefix("helm ").unwrap().to_string();
        assert_eq!(ran(&fake, from).contains(&written), said.is_none(), "{line} {manifests:?}: {answer}");
        match said {
            Some(said) => assert!(answer["refused"] == true && answer["error"].as_str().unwrap().contains(said), "{line}: {answer}"),
            None => assert_eq!(answer["ok"], true, "{line}: {answer}"),
        }
        // The person's own click still does it.
        assert_eq!(machine.clicked(&owner("box-1"), line, &scratch()).await["ok"], true, "{line}");
        assert!(ran(&fake, from).contains(&written));
    }
}

#[tokio::test]
async fn no_tool_of_the_pc_is_sent_to_the_home_network() {
    let fake = Arc::new(Fake { dry_run: EMPTY_RELEASE.into(), ..Fake::default() });
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    machine.start_cluster(&owner("box-1")).await;
    let from = fake.calls.lock().unwrap().len();
    for line in ["helm repo add mine http://10.0.0.1/charts", "helm install web web --repo http://10.0.0.1", "helm pull oci://10.0.0.1/web", "kubectl apply -f https://10.0.0.1/a.yaml", "kubectl delete -f https://10.0.0.1/a.yaml"] {
        let answer = machine.command(&owner("box-1"), line, &scratch()).await;
        assert!(answer["refused"] == true && answer["error"].as_str().unwrap().contains("home network"), "{line}: {answer}");
    }
    assert!(ran(&fake, from).is_empty(), "not even looked at");
    assert_eq!(machine.command(&owner("box-1"), "helm repo add shop https://example.test/charts", &scratch()).await["ok"], true);
}

#[tokio::test]
async fn a_chart_never_takes_a_claim_that_is_there_already() {
    let hook = |event: &str| json!([{"manifest": format!("kind: PersistentVolumeClaim\nmetadata:\n  name: data\n  annotations:\n    helm.sh/hook: {event}\n")}]);
    let claim = "kind: PersistentVolumeClaim\nmetadata:\n  name: data\n";
    let there = "persistentvolumeclaim/data";
    let (install, upgrade) = ("helm install web oci://registry.example/web", "helm upgrade --install web oci://registry.example/web");
    let adopt = format!("{install} --take-ownership --atomic");
    for (line, manifest, hooks, pvcs, ok) in [
        (install, "", hook("pre-install"), there, false),
        (install, "", hook("post-install"), there, false),
        (upgrade, "", hook("pre-install"), there, false),
        (install, "", hook("pre-install"), "", true),
        (install, "", hook("test"), there, true),
        (install, claim, json!([]), there, true),
        (adopt.as_str(), claim, json!([]), there, false),
        (adopt.as_str(), claim, json!([]), "", true),
    ] {
        let release = json!({"name": "web", "namespace": "shop", "manifest": manifest, "hooks": hooks}).to_string();
        let fake = Arc::new(Fake { dry_run: release, pvcs: pvcs.into(), ..Fake::default() });
        let machine = ClusterMachine::with_dir(fake.clone(), scratch());
        machine.start_cluster(&owner("box-1")).await;
        let from = fake.calls.lock().unwrap().len();
        let answer = machine.command(&owner("box-1"), line, &scratch()).await;
        assert_eq!(answer["ok"], ok, "{line} {hooks} {pvcs}: {answer}");
        assert!(ok || answer["error"].as_str().unwrap().contains("PersistentVolumeClaim shop/data"), "{answer}");
        assert_eq!(ran(&fake, from).contains(&line.strip_prefix("helm ").unwrap().to_string()), ok, "{line}");
    }
    // Whether it is there can't be read: nothing runs.
    let release = json!({"name": "web", "namespace": "shop", "manifest": "", "hooks": hook("pre-install")}).to_string();
    let fake = Arc::new(Fake { dry_run: release, pvc_fails: true, ..Fake::default() });
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    machine.start_cluster(&owner("box-1")).await;
    let from = fake.calls.lock().unwrap().len();
    assert_eq!(machine.command(&owner("box-1"), install, &scratch()).await["refused"], true);
    // The name of a chart's object is never read as a flag.
    assert_eq!(ran(&fake, from).last().unwrap(), "get -o name --ignore-not-found --namespace=shop -- PersistentVolumeClaim data");
}

#[tokio::test]
async fn nothing_is_made_that_deletes_kept_data_later() {
    let set = r#"{"kind": "StatefulSet", "metadata": {"name": "db"}, "spec": {"persistentVolumeClaimRetentionPolicy": {"whenDeleted": "Delete"}}}"#;
    let owned = r#"{"kind": "PersistentVolumeClaim", "metadata": {"name": "data", "ownerReferences": [{"kind": "ConfigMap", "name": "boss"}]}}"#;
    let release = |manifest: &str| json!({"name": "web", "namespace": "shop", "manifest": manifest}).to_string();
    let (apply, create, install) = ("kubectl apply -f https://example.test/a.yaml", "kubectl create -f https://example.test/a.yaml", "helm install web oci://registry.example/web");
    let line_of_set = "StatefulSet db: persistentVolumeClaimRetentionPolicy.whenDeleted: Delete";
    for (line, held, said) in [
        (apply, set.to_string(), Some(line_of_set)),
        (create, set.to_string(), Some(line_of_set)),
        (install, release(set), Some(line_of_set)),
        ("helm upgrade web oci://registry.example/web", release(set), Some(line_of_set)),
        (apply, owned.to_string(), Some("PersistentVolumeClaim data: metadata.ownerReferences")),
        (apply, "statefulset.apps/db created".into(), Some("couldn't be read")),
        (apply, set.replace("Delete\"", "Retain\""), None),
    ] {
        let fake = Arc::new(Fake { dry_run: held.clone(), ..Fake::default() });
        let machine = ClusterMachine::with_dir(fake.clone(), scratch());
        machine.start_cluster(&owner("box-1")).await;
        let from = fake.calls.lock().unwrap().len();
        let answer = machine.command(&owner("box-1"), line, &scratch()).await;
        assert_eq!(answer["ok"], said.is_none(), "{line} {held}: {answer}");
        assert!(said.is_none_or(|said| answer["error"].as_str().unwrap().contains(said)), "{answer}");
        let written = line.split_once(' ').unwrap().1.to_string();
        assert_eq!(ran(&fake, from).contains(&written), said.is_none(), "{line}");
    }
}

#[tokio::test]
async fn a_forced_apply_never_takes_kept_data_along() {
    let claim = r#"{"kind": "PersistentVolumeClaim", "metadata": {"name": "data"}}"#;
    for (held, line, ok) in [(claim, "--force", false), (claim, "--force=true", false), ("error: no", "--force", false), (claim, "--force=false", true), (r#"{"kind": "Service"}"#, "--force", true)] {
        let fake = Arc::new(Fake { dry_run: held.into(), ..Fake::default() });
        let machine = ClusterMachine::with_dir(fake.clone(), scratch());
        machine.start_cluster(&owner("box-1")).await;
        let from = fake.calls.lock().unwrap().len();
        let answer = machine.command(&owner("box-1"), &format!("kubectl apply -f https://example.test/a.yaml {line}"), &scratch()).await;
        assert_eq!(answer["ok"], ok, "{held} {line}: {answer}");
        assert_eq!(ran(&fake, from).iter().any(|call| call.starts_with("apply")), ok, "{line}");
    }
}

#[tokio::test]
async fn an_oci_charts_pull_notice_does_not_stop_the_install() {
    // helm 4.3.3 prints these two lines to stdout before the JSON when it pulls an oci:// chart
    // (captured live). The kept-data dry run must read past them, for install and for upgrade.
    const NOTICE: &str = "Pulled: ghcr.io/stefanprodan/charts/podinfo:7.1.0\nDigest: sha256:e8484a4d948b3136f3fdc51dedb2de76cd8dfa6d76b72d24d8bb13fa2722317c\n";
    let release = json!({"name": "pi6", "namespace": "default", "manifest": "kind: Deployment\nmetadata:\n  name: pi6\n"}).to_string();
    for line in ["helm install pi6 oci://ghcr.io/stefanprodan/charts/podinfo", "helm upgrade pi6 oci://ghcr.io/stefanprodan/charts/podinfo"] {
        let fake = Arc::new(Fake { dry_run: format!("{NOTICE}{release}"), ..Fake::default() });
        let machine = ClusterMachine::with_dir(fake.clone(), scratch());
        machine.start_cluster(&owner("box-1")).await;
        let from = fake.calls.lock().unwrap().len();
        let answer = machine.command(&owner("box-1"), line, &scratch()).await;
        assert_eq!(answer["ok"], true, "{line}: {answer}");
        assert!(ran(&fake, from).contains(&line.strip_prefix("helm ").unwrap().to_string()), "{line} ran");
    }
    // An unknown line before the JSON is still 'couldn't be read'; nothing runs.
    let fake = Arc::new(Fake { dry_run: format!("Saving 1 charts\n{release}"), ..Fake::default() });
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    machine.start_cluster(&owner("box-1")).await;
    let from = fake.calls.lock().unwrap().len();
    let answer = machine.command(&owner("box-1"), "helm install pi6 oci://ghcr.io/stefanprodan/charts/podinfo", &scratch()).await;
    assert!(answer["refused"] == true && answer["error"].as_str().unwrap().contains("couldn't be read"), "{answer}");
    let calls = ran(&fake, from);
    assert!(!calls.is_empty() && calls.iter().all(|call| call.contains("--dry-run=")), "looked at, never installed: {calls:?}");
}

#[test]
fn the_persons_helm_settings_never_steer_duckys_helm() {
    let names = ["PATH", "HELM_KUBEAPISERVER", "helm_kubetoken", "HELM_KUBECONTEXT", "HELMET", "KUBECONFIG"].map(std::ffi::OsString::from);
    assert_eq!(persons_helm(names.into_iter()), ["HELM_KUBEAPISERVER", "helm_kubetoken", "HELM_KUBECONTEXT"]);
    // Taken out before Ducky's own HELM_ folders go in.
    let source = SOURCE;
    let run = &source[source.find("async fn run(exe").unwrap()..];
    assert!(run.find("persons_helm(").unwrap() < run.find(".envs(env").unwrap());
}

#[test]
fn the_cluster_machines_own_podman_is_asked_only_while_it_is_up() {
    let host = RealHost::new();
    *host.driver.lock().unwrap() = Some(Driver::Podman { exe: "podman".into(), env: vec![(CONNECTION.into(), "other".into())] });
    *host.name.lock().unwrap() = "uefn-ducky-1-k8s".into();
    let machine = ClusterMachine::with_dir(host, scratch());
    assert!(machine.podman_command(&["stats"]).is_none(), "down: nothing is asked");
    machine.mark(true);
    let command = machine.podman_command(&["stats", "--no-stream"]).unwrap();
    assert_eq!(command.get_args().collect::<Vec<_>>(), ["stats", "--no-stream"]);
    let to: Vec<_> = command.get_envs().filter(|(key, _)| *key == CONNECTION).collect();
    assert_eq!(to, [(std::ffi::OsStr::new(CONNECTION), Some(std::ffi::OsStr::new("uefn-ducky-1-k8s-root")))]);
}

#[test]
fn a_pulled_chart_comes_back_from_the_vm() {
    let (kube, boxes) = (Path::new("/d/data/k8s"), Path::new("/d/sandboxes"));
    let tools = guest_tools(Arch::X64).unwrap();
    let charts = boxes.join("box").join("charts");
    let kubeconfig = kube.join("c1.kubeconfig").to_string_lossy().into_owned();
    let stage = format!("{GUEST_STAGE}/id1");
    for flag in [vec!["-d".to_string(), charts.to_string_lossy().into_owned()], vec![format!("--destination={}", charts.to_string_lossy())]] {
        let args: Vec<String> = ["--kubeconfig", &kubeconfig, "pull", "shop/web"].map(String::from).into_iter().chain(flag).collect();
        let call = guest_call(&tools.helm, &args, kube, boxes, "id1");
        assert!(call.argv.last().unwrap().ends_with(&format!("{stage}/made/0")), "{:?}", call.argv);
        assert_eq!(call.folders, [(format!("{stage}/made/0"), charts.clone(), true)]);
        assert!(call.inputs.is_empty() && call.staged(), "the sandbox's folder is not copied in");
        let script = call.script();
        assert!(script.find(&format!("mkdir -p '{stage}/made/0'")).unwrap() < script.find("'pull'").unwrap(), "{script}");
        assert!(script.contains(&format!("if [ $code -eq 0 ]; then find '{stage}/made/0' -type l -delete")), "{script}");
    }
    // The same letter elsewhere names no folder.
    let list = guest_call(&tools.helm, &["list", "-d"].map(String::from), kube, boxes, "id1");
    assert!(list.folders.is_empty());
}

#[test]
fn what_helm_wrote_lands_in_the_sandbox_and_follows_no_link() {
    let dir = scratch();
    let (from, to, outside) = (dir.join("from"), dir.join("to"), dir.join("outside"));
    for folder in [from.join("web").join("templates"), outside.clone()] {
        std::fs::create_dir_all(folder).unwrap();
    }
    std::fs::write(from.join("web-1.0.0.tgz"), "new").unwrap();
    std::fs::write(from.join("web").join("templates").join("a.yaml"), "a").unwrap();
    std::fs::create_dir_all(&to).unwrap();
    std::fs::write(to.join("web-1.0.0.tgz"), "old").unwrap();
    bring_home(&from, &to, true).unwrap();
    assert_eq!(std::fs::read_to_string(to.join("web-1.0.0.tgz")).unwrap(), "new");
    assert_eq!(std::fs::read_to_string(to.join("web").join("templates").join("a.yaml")).unwrap(), "a");
    // A chart is never unpacked over another; a template's files are written again.
    assert!(bring_home(&from, &to, true).unwrap_err().contains("there already"));
    bring_home(&from, &to, false).unwrap();
    // A link where a folder should go would lead out of the sandbox.
    std::fs::remove_dir_all(to.join("web")).unwrap();
    super::super::super::paths::tests::link_folder(&outside, &to.join("web"));
    assert!(bring_home(&from, &to, false).is_err());
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    let _ = std::fs::remove_dir(to.join("web"));
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn without_a_list_nothing_is_asked() {
    let fake = Arc::new(Fake { dry_run: EMPTY_RELEASE.into(), ..Fake::default() });
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    machine.start_cluster(&owner("box-1")).await;
    let from = fake.calls.lock().unwrap().len();
    for line in ["kubectl apply -f https://example.test/a.yaml", "helm install web oci://registry.example/web"] {
        assert_eq!(machine.command(&owner("box-1"), line, &scratch()).await["ok"], true, "{line}");
    }
    // Each is looked at for kept data, and runs once, as written.
    let ran: Vec<String> = ran(&fake, from).into_iter().filter(|call| !call.contains("--dry-run=")).collect();
    assert_eq!(ran, ["apply -f https://example.test/a.yaml", "install web oci://registry.example/web"]);
    assert!(fake.asked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_network_rule_lets_a_cluster_stop_but_not_start_again() {
    let (fake, machine) = with_nodes(1);
    machine.start_cluster(&owner("box-1")).await;
    *fake.rule.lock().unwrap() = Some(BuildNetwork::None);
    assert_eq!(machine.halt_cluster(&owner("box-1")).await["ok"], true);
    assert_eq!(machine.start_cluster(&owner("box-1")).await["refused"], true);
    assert_eq!(nodes(&fake, "start"), 0);
}

#[tokio::test]
async fn remove_still_checks_claims() {
    // A stopped cluster: started to read its claims, and kept while it holds one.
    let fake = Arc::new(Fake { pvcs: r#"{"items": [{"metadata": {"name": "data-db-0", "namespace": "default"}}]}"#.into(), ..Fake::default() });
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    machine.start_cluster(&owner("box-1")).await;
    machine.halt_cluster(&owner("box-1")).await;
    let kept = machine.stop_cluster(&owner("box-1"), Ok(0)).await;
    assert!(kept["refused"] == true && kept["error"].as_str().unwrap().contains("default/data-db-0"), "{kept}");
    assert!(kinds(&fake, "delete").is_empty() && nodes(&fake, "start") == 1);
    assert_eq!((nodes(&fake, "stop"), machine.clusters()[0].2), (2, false), "it was stopped, so it is stopped again");
    // The same for a delete in it, which has to start it too.
    let gone = machine.command(&owner("box-1"), "kubectl delete deploy web", &scratch()).await;
    assert_eq!((&gone["ok"], &gone["note"]), (&json!(true), &json!(HALTED_AGAIN)), "{gone}");
    assert_eq!((nodes(&fake, "start"), nodes(&fake, "stop")), (2, 3));
    // Without claims it is deleted with its files, and there is none any more.
    let fake = Arc::new(Fake::default());
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    machine.start_cluster(&owner("box-1")).await;
    machine.halt_cluster(&owner("box-1")).await;
    assert_eq!(machine.stop_cluster(&owner("box-1"), Ok(0)).await["deleted"], cluster_name(&owner("box-1")));
    assert_eq!(kinds(&fake, "delete").len(), 1);
    assert!(machine.clusters().is_empty() && machine.idle_expired(Instant::now() + IDLE_STOP));
}

#[tokio::test]
async fn a_kept_volume_outside_the_cluster_does_not_block_the_stop() {
    let fake = Arc::new(Fake::default());
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    machine.start_cluster(&owner("box-1")).await;
    let answer = machine.stop_cluster(&owner("box-1"), Ok(1)).await;
    let cluster = cluster_name(&owner("box-1"));
    assert_eq!((&answer["ok"], &answer["deleted"], &answer["kept_volumes"]), (&json!(true), &json!(cluster), &json!(1)), "{answer}");
    assert!(answer["note"].as_str().unwrap().contains("1 named volume(s) outside the cluster are untouched"));
    // Only the cluster is deleted, by its name: no call names a volume.
    assert_eq!(kinds(&fake, "delete").len(), 1);
    assert!(!fake.calls.lock().unwrap().iter().flatten().any(|word| word == "volume"));
}

#[tokio::test]
async fn an_owned_empty_cluster_is_deleted_with_its_kubeconfig() {
    let fake = Arc::new(Fake::default());
    let dir = scratch();
    let machine = ClusterMachine::with_dir(fake.clone(), dir.clone());
    machine.start_cluster(&owner("box-1")).await;
    machine.cluster_started(); // a second cluster's count, to see only one is given back
    let answer = machine.stop_cluster(&owner("box-1"), Ok(0)).await;
    assert_eq!((answer["ok"].clone(), answer["explain"].clone()), (json!(true), json!(STOP_EXPLAINED)), "{answer}");
    let cluster = cluster_name(&owner("box-1"));
    assert_eq!(kinds(&fake, "delete")[0][3..5], ["--name".to_string(), cluster.clone()]);
    assert!(!machine.kubeconfig(&cluster).exists() && !dir.join(format!("{cluster}.kind.yaml")).exists());
    assert!(machine.registry().is_empty());
    assert!(!machine.idle_expired(Instant::now() + IDLE_STOP), "one cluster is still counted");
    machine.cluster_stopped();
    assert!(machine.idle_expired(Instant::now() + IDLE_STOP));
}

#[tokio::test]
async fn listing_clusters_starts_nothing() {
    let fake = Arc::new(Fake::default());
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    machine.mark(true);
    machine.registry().insert("ducky-c1-shop".into(), owner("box-1"));
    machine.registry().insert("ducky-c2-blog".into(), OwnerKey::new("c2", "box-2"));
    let listed = machine.clusters();
    assert_eq!(listed, [("ducky-c1-shop".to_string(), owner("box-1"), true), ("ducky-c2-blog".to_string(), OwnerKey::new("c2", "box-2"), true)]);
    assert_eq!(fake.touched(), 0);
    assert!(fake.calls.lock().unwrap().is_empty(), "no kind, kubectl or podman call");
    let _: fn() -> Vec<(String, OwnerKey, bool)> = list; // the inventory's ClusterList shape
}

#[tokio::test]
async fn a_stopped_machine_lists_its_clusters_as_not_running() {
    let fake = Arc::new(Fake::default());
    let machine = ClusterMachine::with_dir(fake.clone(), scratch());
    machine.start_cluster(&owner("box-1")).await;
    assert!(machine.clusters()[0].2);
    machine.stop().await.unwrap();
    let listed = machine.clusters();
    assert_eq!(listed, [(cluster_name(&owner("box-1")), owner("box-1"), false)]);
    let calls = fake.calls.lock().unwrap().len();
    let _ = machine.clusters();
    assert_eq!(fake.calls.lock().unwrap().len(), calls);
}

/// This module's code up to its first test-only item.
fn code() -> &'static str {
    SOURCE.split("#[cfg(test)]").next().unwrap()
}

#[test]
fn the_cluster_machine_gets_a_private_appdata() {
    let data = data_dir();
    let env = podman_env(&data, Path::new(r"C:\tools\podman\usr\bin"));
    let get = |key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
    assert_eq!(get("APPDATA"), Some(data.join("appdata").to_string_lossy().into_owned()));
    assert_ne!(std::env::var("APPDATA").ok(), get("APPDATA"), "never the person's own profile");
    for (key, sub) in [("USERPROFILE", "home"), ("HOME", "home"), ("XDG_DATA_HOME", "data"), ("TEMP", "temp"), ("TMP", "temp"), ("APPDATA", "appdata")] {
        assert_eq!(get(key), Some(data.join(sub).to_string_lossy().into_owned()), "{key}");
        assert!(PROFILE_DIRS.contains(&sub), "{sub} is created before Podman runs");
    }
}

#[test]
fn cluster_container_commands_name_the_cluster_machine() {
    let base = vec![("HOME".to_string(), "h".to_string()), (CONNECTION.to_string(), "podman-machine-default".to_string())];
    let env = container_env(&base, "uefn-ducky-1a2b3c4d-k8s");
    let named: Vec<_> = env.iter().filter(|(k, _)| k == CONNECTION).map(|(_, v)| v.as_str()).collect();
    assert_eq!(named, ["uefn-ducky-1a2b3c4d-k8s"], "the person's default connection is replaced");
    assert!(env.contains(&("HOME".to_string(), "h".to_string())));
    // RealHost::podman names the machine on every call that is not `podman machine …`.
    let source = code();
    assert!(source.contains("run(&exe, &args, &container_env(&env, &self.connection()), seconds)"));
    assert!(source.contains("format!(\"{}-root\", self.name())"), "the rootful machine's connection");
    assert!(source.contains("args.first().map(String::as_str) == Some(\"machine\")"));
}

#[test]
fn cluster_podman_calls_never_read_stdin() {
    // S1.13: `machine start` of a non-default machine can wait on a hidden [y/N] prompt.
    let source = code();
    for head in ["async fn run(", "async fn run_logged("] {
        let run_fn = source.split(head).nth(1).and_then(|rest| rest.split("\n}\n").next()).unwrap();
        assert!(run_fn.contains(".stdin(Stdio::null())"), "{run_fn}");
    }
    let piped = [".stdin(Stdio::", "piped())"].concat();
    let inherited = [".stdin(Stdio::", "inherit())"].concat();
    assert!(!source.contains(&piped) && !source.contains(&inherited));
    assert_eq!(source.matches("tokio::process::Command::new(").count(), 3, "run, run_logged and wsl_version only");
}

#[test]
fn the_cluster_machine_is_made_with_drive_mounting_off() {
    let args = windows_init_args("uefn-ducky-1a2b3c4d-k8s");
    assert_eq!(args, ["machine", "init", "uefn-ducky-1a2b3c4d-k8s", "--now", "--rootful", "--cpus", "2", "--memory", "4096", "--disk-size", "40"]);
    assert!(!args.iter().any(|arg| arg.starts_with("-v") || arg == "--volume"));
    let script = hide_drives_script();
    assert!(script.contains("[automount]\\nenabled=false\\nmountFsTab=false"), "{script}");
    assert!(script.contains("[interop]\\nenabled=false\\nappendWindowsPath=false"), "{script}");
    assert!(script.contains("grep -v ' drvfs ' /etc/fstab") && script.ends_with("echo ducky-k8s-hidden"));
    let lima = lima_create_args(LIMA_INSTANCE);
    assert!(lima.contains(&"--mount-none".to_string()) && lima.contains(&"--memory=4".to_string()));
    // GitHub's Intel Macs (DUCKY_TEST_VM_CPUS=1) boot a vz guest with one CPU only; anything
    // else, or no override, keeps the cluster VM's two.
    assert!(lima_create_args_with(LIMA_INSTANCE, Some("1")).contains(&"--cpus=1".to_string()));
    for other in [None, Some(""), Some("0"), Some("3"), Some("two")] {
        assert!(lima_create_args_with(LIMA_INSTANCE, other).contains(&"--cpus=2".to_string()), "{other:?}");
    }
    // Only a dropped ssh is tried once more, never rules the guest refused.
    assert!(ssh_dropped("the guest firewall refused the rules: kex_exchange_identification: read: Connection reset by peer"));
    assert!(!ssh_dropped("the guest firewall refused the rules: iptables: Bad rule (does a matching rule exist in that chain?)"));
    assert!(!lima.iter().any(|arg| arg.starts_with("--mount=") || arg.starts_with("--set")));
    // This computer's VM type: QEMU (with KVM) for Linux's cluster VM, vz for the Mac's.
    assert!(lima.contains(&format!("--vm-type={}", super::super::macos::vm_type())));
    assert_ne!(LIMA_INSTANCE, "ducky", "never Ducky's own VM, which mounts the sandboxes folder");
    let data = std::env::temp_dir().join(format!("ducky-k8s-{}", crate::api::uuid4()));
    let name = machine_name(&data);
    assert!(name.starts_with("uefn-ducky-") && name.ends_with("-k8s"), "{name}");
    assert_eq!(machine_name(&data), name, "kept once made");
    let _ = std::fs::remove_dir_all(data);
}

/// WSL 3.0.5's mounts in a distro with automount off (read on a real PC): its own driver
/// share and tmpfs folders, nothing of the PC.
const WSL_OWN: &str = "none /mnt/wsl tmpfs rw,relatime 0 0\n\
        drivers /usr/lib/wsl/drivers 9p ro,nosuid,nodev,noatime,aname=drivers;fmask=222;dmask=222,cache=0x5,access=client,msize=65536,trans=fd,rfd=8,wfd=8 0 0\n\
        none /mnt/wslg tmpfs rw,relatime 0 0\n\
        /dev/sdd /mnt/wslg/distro ext4 ro,relatime,discard,errors=remount-ro,data=ordered 0 0";
/// The same PC's C: drive as automount mounts it.
const WSL_C: &str = "C:\\134 /mnt/c 9p rw,noatime,aname=drvfs;path=C:\\;uid=1000;gid=1000;symlinkroot=/mnt/,cache=0x5,access=client,msize=65536,trans=fd,rfd=6,wfd=6 0 0";

#[test]
fn a_machine_script_travels_as_one_quoted_word() {
    let script = hide_drives_script();
    let args = podman_ssh_args("uefn-ducky-1a2b3c4d-k8s", true, &script);
    assert_eq!(&args[..6], ["machine", "ssh", "uefn-ducky-1a2b3c4d-k8s", "sudo", "sh", "-c"]);
    assert_eq!(args.len(), 7, "the whole script is one argument");
    assert_eq!(args[6], wsl::quote(&script));
    assert!(args[6].starts_with("'set -e; ") && args[6].ends_with("echo ducky-k8s-hidden'"), "{}", args[6]);
    // The drive check's own quotes survive the remote shell.
    let check = podman_ssh_args("m", false, &drive_check_script());
    assert_eq!(&check[..5], ["machine", "ssh", "m", "sh", "-c"]);
    assert_eq!(check[5], wsl::quote(&drive_check_script()));
}

#[test]
fn the_drive_check_passes_wsls_own_driver_share_and_refuses_any_drive() {
    let check = drive_check_script();
    assert!(check.contains("/proc/mounts") && check.contains("/mnt/c /Users"));
    let said = |mounts: &str, listed: &str| drives_hidden(&Ok(format!("{mounts}\n{LISTED}\n{listed}")));
    assert!(said(WSL_OWN, ""), "WSL's own driver share is no drive");
    assert!(!said(&format!("{WSL_OWN}\n{WSL_C}"), ""), "C: mounted");
    for drive in [
        "D: /mnt/d drvfs rw 0 0",
        "x /data 9p rw,aname=drvfs;path=E:\\ 0 0",
        "mount0 /Users virtiofs rw 0 0",
        "share /home/me/pc 9p rw,trans=virtio 0 0",
        "me@pc:/ /mnt/pc fuse.sshfs rw 0 0",
        "drivers /usr/lib/wsl/drivers 9p rw,aname=drivers; 0 0",
        "tmp /mnt/e tmpfs rw 0 0",
    ] {
        assert!(!said(&format!("{WSL_OWN}\n{drive}"), ""), "{drive}");
    }
    assert!(!said(WSL_OWN, "Windows\nUsers\n"), "something in /mnt/c or /Users");
    assert!(!drives_hidden(&Ok(WSL_OWN.to_string())), "no marker: the check didn't finish");
    assert!(!drives_hidden(&Ok(String::new())));
    assert!(!drives_hidden(&Err("ssh: exit 255".into())));
}

#[tokio::test]
async fn a_machine_that_shows_the_pcs_drives_is_refused() {
    let fake = Arc::new(Fake { shows_drives: true, ..Fake::default() });
    let machine = ClusterMachine::new(fake.clone());
    let answer = machine.ensure().await;
    assert_eq!(answer["ok"], false);
    let error = answer["error"].as_str().unwrap();
    assert!(error.starts_with("A real cluster isn't available on this PC: ") && error.contains("can still see the PC's drives"), "{error}");
    assert!(error.ends_with("Use sandbox_kube_apply."));
    assert_eq!(fake.stops.load(Ordering::SeqCst), 1, "a machine that shows the drives is stopped");
    assert!(!machine.is_up());
    // A WSL update turning automount back on is caught on the next setup too.
    let answer = machine.ensure().await;
    assert_eq!(answer["ok"], false);
    assert_eq!(fake.creates.load(Ordering::SeqCst), 2, "the refused machine was removed, not kept");
}

#[tokio::test]
async fn a_cluster_machine_that_shows_drives_or_has_no_bridge_is_removed_and_refused() {
    for (shows_drives, no_bridge, said) in [(true, false, "can still see the PC's drives"), (false, true, "can't make kind's bridge network (netavark")] {
        let fake = Arc::new(Fake { shows_drives, no_bridge, ..Fake::default() });
        let machine = ClusterMachine::new(fake.clone());
        let answer = machine.ensure().await;
        let error = answer["error"].as_str().unwrap();
        assert_eq!(answer["ok"], false);
        assert!(error.starts_with("A real cluster isn't available on this PC: ") && error.contains(said) && error.ends_with("Use sandbox_kube_apply."), "{error}");
        assert_eq!(fake.removes.load(Ordering::SeqCst), 1);
        assert!(!fake.made.load(Ordering::SeqCst) && !machine.is_up());
    }
    assert!(BRIDGE_CHECK.contains("podman network create") && BRIDGE_CHECK.ends_with("echo ducky-bridge-ok"));
}

#[tokio::test]
async fn an_old_wsl_is_refused_before_anything_is_made() {
    let fake = Arc::new(Fake { old_wsl: true, ..Fake::default() });
    let answer = ClusterMachine::new(fake.clone()).ensure().await;
    assert_eq!(
        answer["error"],
        "A real cluster needs WSL 2.7.5 or later (this PC has 2.5.7). Update WSL in the Sandbox tab, or use sandbox_kube_apply."
    );
    assert_eq!(fake.touched(), 0, "nothing downloaded, made or started");
}

#[tokio::test]
async fn windows_arm64_is_refused() {
    let fake = Arc::new(Fake { arm: true, ..Fake::default() });
    let answer = ClusterMachine::new(fake.clone()).ensure().await;
    assert_eq!(answer["error"], WINDOWS_ARM64);
    assert_eq!(WINDOWS_ARM64, "A real cluster isn't available on Windows ARM64 yet. Use sandbox_kube_apply.");
    assert_eq!(fake.touched(), 0);
}

#[test]
fn no_rootless_cluster_machine_on_windows() {
    assert!(windows_init_args("uefn-ducky-1a2b3c4d-k8s").contains(&"--rootful".to_string()));
    // The only `machine init` of this module is the rootful one: no rootless fallback.
    let source = SOURCE;
    let init = ["\"machine\", \"init\""].concat();
    assert_eq!(source.matches(&init).count(), 1, "windows_init_args only");
    assert!(source.contains("windows_init_args(&self.name())"));
}

#[tokio::test]
async fn a_small_pc_is_refused_with_the_reason() {
    assert_eq!(refusal(&facts(Os::Linux, Arch::X64, 4)).as_deref(), Some(SMALL_PC));
    assert_eq!(refusal(&facts(Os::Macos, Arch::Arm64, 16)), None);
    let mut unknown = facts(Os::Linux, Arch::X64, 0);
    assert_eq!(refusal(&unknown), None, "unknown memory never refuses");
    unknown.memory_bytes = 7 * GB + 800 * 1024 * 1024;
    assert_eq!(refusal(&unknown), None, "an 8 GB PC's usable RAM passes");
    let mut unknown_wsl = facts(Os::Windows, Arch::X64, 16);
    unknown_wsl.wsl_version = None;
    assert!(refusal(&unknown_wsl).unwrap().contains("(this PC has an unknown version)"));
    let mut no_wsl = facts(Os::Windows, Arch::X64, 16);
    no_wsl.wsl_reason = Some("Update WSL: run wsl --update.".into());
    assert!(refusal(&no_wsl).unwrap().starts_with("A real cluster isn't available on this PC: WSL isn't ready"));
    let fake = Arc::new(Fake { small: true, ..Fake::default() });
    let answer = ClusterMachine::new(fake.clone()).ensure().await;
    assert_eq!((answer["ok"].clone(), answer["error"].clone()), (json!(false), json!(SMALL_PC)));
    assert_eq!(fake.tool_calls.load(Ordering::SeqCst) + fake.creates.load(Ordering::SeqCst), 0, "nothing downloaded or made");
}

#[test]
fn the_macs_cluster_tools_are_the_pinned_linux_builds_checked_in_the_vm() {
    for arch in [Arch::X64, Arch::Arm64] {
        let tools = guest_tools(arch).unwrap();
        for (path, name) in [(&tools.kind, "kind"), (&tools.kubectl, "kubectl"), (&tools.helm, "helm")] {
            let path = path.to_string_lossy();
            assert!(path.starts_with(&format!("{GUEST_ROOT}/tools/")) && path.ends_with(&format!("/{name}")), "{path}");
        }
        let script = guest_tools_script(arch).unwrap();
        for row in kind::TOOLS.iter().filter(|row| row.os == Os::Linux && row.arch == arch) {
            assert!(script.contains(row.url) && script.contains(row.sha256), "{} {:?} is pinned", row.name, arch);
        }
        assert_eq!(script.matches("sha256sum -c -").count(), 3, "every download is hash-checked");
        assert_eq!(script.matches("curl ").count(), 3);
        assert!(!script.contains("darwin") && !script.contains("windows"), "only Linux builds run in the VM");
        assert!(script.contains("tar -xzf") && script.starts_with("set -e") && script.ends_with(&format!("echo {GUEST_TOOLS_OK}")));
    }
}

#[test]
fn a_guest_call_keeps_kubeconfigs_in_the_vm_and_copies_files_for_one_call() {
    let (kube, boxes) = (Path::new("/d/data/k8s"), Path::new("/d/sandboxes"));
    let tools = guest_tools(Arch::Arm64).unwrap();
    let words = |list: &[&str]| -> Vec<String> { list.iter().map(|w| w.to_string()).collect() };
    let at = |p: PathBuf| p.to_string_lossy().into_owned();
    let (config, kubeconfig) = (at(kube.join("c1.kind.yaml")), at(kube.join("c1.kubeconfig")));
    let stage = format!("{GUEST_STAGE}/id1");

    // kind's create: the config goes in for this call, the kubeconfig is made in the VM and comes back.
    let create = guest_call(&tools.kind, &words(&["create", "cluster", "--name", "c1", "--image", kind::NODE_IMAGE, "--config", &config, "--kubeconfig", &kubeconfig]), kube, boxes, "id1");
    assert_eq!(create.argv[0], tools.kind.to_string_lossy());
    assert_eq!(create.argv[6], kind::NODE_IMAGE, "other words pass as given");
    assert_eq!(create.argv[8], format!("{stage}/in/0/c1.kind.yaml"));
    assert_eq!(create.argv[10], format!("{GUEST_ROOT}/kube/c1.kubeconfig"));
    assert_eq!(create.inputs, vec![(kube.join("c1.kind.yaml"), format!("{stage}/in/0"))]);
    assert_eq!(create.outputs, vec![(format!("{GUEST_ROOT}/kube/c1.kubeconfig"), format!("{stage}/out/0"), kube.join("c1.kubeconfig"))]);
    assert!(create.staged() && create.removes.is_empty());
    let script = create.script();
    assert!(script.contains("export KIND_EXPERIMENTAL_PROVIDER=podman") && script.contains(&format!("HELM_DATA_HOME='{GUEST_ROOT}/helm/data'")), "{script}");
    assert!(script.contains(&format!("if [ $code -eq 0 ]; then mkdir -p '{stage}/out'; cp '{GUEST_ROOT}/kube/c1.kubeconfig' '{stage}/out/0'")), "{script}");
    assert!(script.contains("chmod 600") && script.ends_with("exit $code"), "the tool's own status, the copy readable by the guest user only");

    // kubectl with Ducky's kubeconfig and a checked sandbox file (both spellings of -f).
    let file = at(boxes.join("box").join("work").join("a.yaml"));
    let apply = guest_call(&tools.kubectl, &words(&["--kubeconfig", &kubeconfig, "apply", "-f", &file]), kube, boxes, "id1");
    assert_eq!(apply.argv[2], format!("{GUEST_ROOT}/kube/c1.kubeconfig"));
    assert_eq!(apply.argv[5], format!("{stage}/in/0/a.yaml"));
    assert!(apply.outputs.is_empty() && apply.removes.is_empty(), "kubectl never copies a kubeconfig back");
    let inline = guest_call(&tools.kubectl, &words(&["apply", &format!("-f={file}")]), kube, boxes, "id1");
    assert_eq!(inline.argv[2], format!("-f={stage}/in/0/a.yaml"));
    assert_eq!(inline.inputs.len(), 1);

    // Each file of a list goes in, with its key; other words that look like one don't.
    let (one, two) = (at(boxes.join("box").join("a.txt")), at(boxes.join("box").join("b.txt")));
    for list in [words(&["create", "configmap", "x", "--from-file", &format!("key={one},{two}")]), words(&["create", "configmap", "x", &format!("--from_file=key={one},{two}")])] {
        let map = guest_call(&tools.kubectl, &list, kube, boxes, "id1");
        assert!(map.argv.last().unwrap().ends_with(&format!("key={stage}/in/0/a.txt,{stage}/in/1/b.txt")), "{:?}", map.argv);
        assert_eq!(map.inputs, vec![(PathBuf::from(&one), format!("{stage}/in/0")), (PathBuf::from(&two), format!("{stage}/in/1"))]);
    }
    let set = guest_call(&tools.helm, &words(&["install", "web", "shop/web", "--set-file", &format!("script={one}"), "-f", &format!("{two},https://example.test/v.yaml")]), kube, boxes, "id1");
    assert_eq!(set.argv[5..], [format!("script={stage}/in/0/a.txt"), "-f".into(), format!("{stage}/in/1/b.txt,https://example.test/v.yaml")]);
    let literal = guest_call(&tools.kubectl, &words(&["create", "configmap", "x", "--from-literal", &format!("key={one}")]), kube, boxes, "id1");
    assert!(!literal.staged() && literal.argv[5] == format!("key={one}"));

    // A plain command crosses nothing; a raw API path is no file.
    let raw = guest_call(&tools.kubectl, &words(&["--kubeconfig", &kubeconfig, "get", "--raw", "/api/v1/namespaces"]), kube, boxes, "id1");
    assert!(!raw.staged() && raw.argv[5] == "/api/v1/namespaces");
    assert!(!raw.script().contains("if [ $code"), "nothing to do after it");

    // kind's delete takes the VM's kubeconfig; the load's archive goes in.
    let delete = guest_call(&tools.kind, &words(&["delete", "cluster", "--name", "c1", "--kubeconfig", &kubeconfig]), kube, boxes, "id1");
    assert_eq!(delete.removes, vec![format!("{GUEST_ROOT}/kube/c1.kubeconfig")]);
    assert!(!delete.staged());
    let archive = at(kube.join("load").join("c1-x.tar"));
    let load = guest_call(&tools.kind, &words(&["load", "image-archive", &archive, "--name", "c1"]), kube, boxes, "id1");
    assert_eq!(load.inputs, vec![(kube.join("load").join("c1-x.tar"), format!("{stage}/in/0"))]);
    assert_eq!(load.argv[3], format!("{stage}/in/0/c1-x.tar"));
}

#[test]
fn the_macs_cluster_calls_add_no_mount_and_never_refuse_as_unset() {
    let argv: Vec<String> = ["podman", "stop", "n1"].map(String::from).into();
    assert_eq!(lima_shell_args(LIMA_INSTANCE, true, &argv), ["shell", "--workdir", "/", "ducky-k8s", "sudo", "podman", "stop", "n1"]);
    let (save, copy, gone) = lima_save_args("ducky-0123", "ducky-b852d893/web:1", Path::new("/d/data/k8s/load/c1-x.tar"), "id1");
    assert_eq!(save, ["shell", "--workdir", "/", "ducky-0123", "podman", "save", "--format", "docker-archive", "-o", "/tmp/ducky-load-id1.tar", "ducky-b852d893/web:1"]);
    assert_eq!(copy, ["copy".to_string(), "ducky-0123:/tmp/ducky-load-id1.tar".into(), Path::new("/d/data/k8s/load/c1-x.tar").to_string_lossy().into_owned()]);
    assert_eq!(gone, ["shell", "--workdir", "/", "ducky-0123", "rm", "-f", "/tmp/ducky-load-id1.tar"]);
    let source = code();
    assert!(!source.contains(&["MAC", "_KIND"].concat()), "every Mac arm is built");
    assert!(!source.contains("\"--mount=") && !source.contains("\"--set"), "neither VM gets a mount");
    assert!(source.contains("super::macos::block_host(LIMA_INSTANCE)"), "the guest firewall comes before the cluster");
}

/// The real Lima arms against a stand-in `limactl` that logs its words.
#[cfg(unix)]
#[tokio::test]
async fn the_mac_arms_run_in_the_cluster_vm_through_limactl() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch();
    let (fake, log) = (dir.join("limactl"), dir.join("log"));
    std::fs::write(&fake, format!("#!/bin/sh\nprintf '%s|' \"$@\" >> '{}'\necho >> '{}'\n", log.display(), log.display())).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let host = RealHost { driver: Mutex::new(Some(Driver::Lima { limactl: fake, home: dir.join("lima") })), name: Mutex::new(LIMA_INSTANCE.into()) };
    let lines = || std::fs::read_to_string(&log).unwrap_or_default().lines().map(String::from).collect::<Vec<_>>();
    assert!(host.runs_kind().is_ok());
    host.node("stop", "c1-control-plane").await.unwrap();
    host.network_rm(KIND_NETWORK).await.unwrap();
    host.limit_node("c1-control-plane", CLUSTER_SHARE).await.unwrap();
    assert_eq!(
        lines(),
        [
            "shell|--workdir|/|ducky-k8s|sudo|podman|stop|c1-control-plane|",
            "shell|--workdir|/|ducky-k8s|sudo|podman|network|rm|kind|",
            "shell|--workdir|/|ducky-k8s|sudo|podman|update|--memory|2048m|--cpus|1|c1-control-plane|",
        ]
    );
    let tools = host.tools().await.unwrap();
    assert!(tools.kubectl.starts_with(GUEST_ROOT));
    let kubeconfig = crate::app_data_dir().join("k8s").join("c1.kubeconfig").to_string_lossy().into_owned();
    host.tool(&tools.kubectl, &["--kubeconfig".into(), kubeconfig, "get".into(), "pods".into()], 30).await.unwrap();
    let all = std::fs::read_to_string(&log).unwrap();
    assert!(all.contains(&format!("shell|--workdir|/|ducky-k8s|sudo|sh|-c|mkdir -p '{GUEST_ROOT}/kube'")), "{all}");
    assert!(all.contains(&format!("'{}' '--kubeconfig' '{GUEST_ROOT}/kube/c1.kubeconfig' 'get' 'pods'; code=$?", tools.kubectl.display())), "{all}");
    assert!(!all.contains("copy|"), "a plain command copies nothing: {all}");
    let _ = std::fs::remove_dir_all(dir);
}

/// WSL's warning about a folder of the PC's PATH is no reason: alone, the exit code is told.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_cluster_program_never_gives_an_empty_reason() {
    let dir = scratch();
    let (sh, script, log) = (Path::new("/bin/sh"), dir.join("fails"), dir.join("words.log"));
    let warning = r"wsl: Failed to translate 'X:\Program Files\X'";
    let real = r"wsl: Failed to mount 'X:\', see dmesg for more details.";
    for (said, reason) in [(warning.to_string(), "it ended with exit code 7"), (format!("{warning}\n{real}"), real)] {
        std::fs::write(&script, format!("cat >&2 <<'END'\n{said}\nEND\nexit 7\n")).unwrap();
        let args = [script.to_string_lossy().into_owned()];
        let told = [run(sh, &args, &[], 30).await.unwrap_err(), run_logged(sh, &args, &[], 30, &log).await.unwrap_err()];
        for told in told {
            assert_eq!(told, format!("sh {}: {reason}", args[0]));
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// A stand-in `limactl` that logs its words; its first `start` makes the instance, says
/// `fatal` and fails, every later call works.
fn failing_once(dir: &Path, fatal: &str) -> (RealHost, PathBuf) {
    let (log, tried, home) = (dir.join("log"), dir.join("tried"), dir.join("lima"));
    let instance = home.join(LIMA_INSTANCE);
    let (yaml, at) = (instance.join("lima.yaml"), |p: &Path| p.display().to_string());
    std::fs::create_dir_all(&home).unwrap();
    #[cfg(windows)]
    let fake = {
        let fake = dir.join("limactl.cmd");
        let text = format!(
            "@echo off\r\necho %*>>\"{}\"\r\nif not \"%~1\"==\"start\" exit /b 0\r\nif exist \"{tried}\" exit /b 0\r\necho x>\"{tried}\"\r\nmkdir \"{}\"\r\necho x>\"{}\"\r\necho {fatal} 1>&2\r\nexit /b 1\r\n",
            at(&log), at(&instance), at(&yaml), tried = at(&tried)
        );
        std::fs::write(&fake, text).unwrap();
        fake
    };
    #[cfg(unix)]
    let fake = {
        use std::os::unix::fs::PermissionsExt;
        let fake = dir.join("limactl");
        let text = format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\n[ \"$1\" = shell ] && cat > /dev/null\n[ \"$1\" = start ] || exit 0\n[ -f '{tried}' ] && exit 0\necho x > '{tried}'\nmkdir -p '{}'\necho x > '{}'\necho '{fatal}' >&2\nexit 1\n",
            at(&log), at(&instance), at(&yaml), tried = at(&tried)
        );
        std::fs::write(&fake, text).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        fake
    };
    (RealHost { driver: Mutex::new(Some(Driver::Lima { limactl: fake, home })), name: Mutex::new(LIMA_INSTANCE.into()) }, log)
}

#[tokio::test]
async fn a_cluster_vm_that_never_answered_is_stopped_and_started_once_more() {
    let calls = |log: &Path| -> Vec<String> { std::fs::read_to_string(log).unwrap().lines().map(|l| l.replace('"', "").trim().to_string()).collect() };
    let dir = scratch();
    let (host, log) = failing_once(&dir, "level=fatal msg=did not receive an event with the `running` status");
    host.lima_up().await.expect("the second start works");
    let said = calls(&log);
    assert_eq!(said.len(), 4, "{said:?}");
    assert!(said[0].starts_with("start --tty=false --name=ducky-k8s"), "{said:?}");
    assert!(said[1].starts_with("shell "), "a guest that is still installing would be waited for: {said:?}");
    assert_eq!(said[2..], ["stop --force ducky-k8s", "start --tty=false ducky-k8s"], "stopped first, and never made twice");
    let kept = std::fs::read_to_string(dir.join("lima").join(VM_LOG)).unwrap();
    assert!(kept.contains("did not receive an event"), "the first start's words are kept through the second: {kept}");
    let _ = std::fs::remove_dir_all(dir);

    // A bad setting is no reason to try again, but its half-started VM is not left either.
    let dir = scratch();
    let (host, log) = failing_once(&dir, "level=fatal msg=field vmType must be one of qemu, vz");
    assert!(host.lima_up().await.unwrap_err().contains("must be one of"));
    let said = calls(&log);
    assert_eq!((said.len(), said[1].as_str()), (2, "stop --force ducky-k8s"), "{said:?}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_last_words_of_a_vm_start_are_plain() {
    // limactl 2.x without a terminal, word for word.
    let log = "time=\"2026-12-24T16:40:18Z\" level=info msg=\"Terminal is not available, proceeding without opening an editor\"\ntime=\"2026-12-24T16:40:19Z\" level=info msg=\"Attempting to download the image\" arch=x86_64 digest= location=\"https://download.fedoraproject.org/f.qcow2\"\n";
    assert_eq!(last_step(log).as_deref(), Some("Attempting to download the image"));
    assert_eq!(last_step("Downloading the image\n12.5 MiB / 500 MiB\r80.0 MiB / 500 MiB\r").as_deref(), Some("80.0 MiB / 500 MiB"));
    assert_eq!(last_step("\n \n"), None);
    assert!(VM_LOG.starts_with('_'), "Lima reads every other name in its home as a VM");
}

#[test]
fn the_wsl_version_is_read_in_any_language() {
    assert_eq!(parse_wsl_version("WSL version: 2.5.7.0\nKernel version: 6.6.87.1-1\n"), Some((2, 5, 7)));
    assert_eq!(parse_wsl_version("WSL-Version: 2.7.5.0\n"), Some((2, 7, 5)));
    assert_eq!(parse_wsl_version("\n  Version de WSL : 2.10.1.0"), Some((2, 10, 1)));
    assert_eq!(parse_wsl_version("Invalid command line option"), None);
    assert!((2, 10, 1) >= MIN_WSL_ROOTFUL && (2, 7, 4) < MIN_WSL_ROOTFUL);
}

#[tokio::test]
async fn two_callers_set_the_machine_up_once() {
    let fake = Arc::new(Fake::default());
    let machine = ClusterMachine::new(fake.clone());
    let (one, two) = tokio::join!(machine.ensure(), machine.ensure());
    let answers = [one, two];
    assert_eq!(answers.iter().filter(|a| a["ok"] == true).count(), 1, "{answers:?}");
    assert!(answers.iter().any(|a| a["setting_up"] == true && a["error"] == SETTING_UP), "{answers:?}");
    let again = machine.ensure().await;
    assert_eq!((again["ok"].clone(), again["already"].clone()), (json!(true), json!(true)));
    assert_eq!(fake.creates.load(Ordering::SeqCst), 1);
    assert_eq!(again["machine"], "uefn-ducky-1a2b3c4d-k8s");
}

#[tokio::test]
async fn the_machine_stops_after_ten_idle_minutes() {
    let fake = Arc::new(Fake::default());
    let machine = ClusterMachine::new(fake.clone());
    assert_eq!(machine.ensure().await["ok"], true);
    let now = Instant::now();
    assert!(!machine.idle_expired(now + IDLE_STOP - Duration::from_secs(1)));
    machine.cluster_started();
    assert!(!machine.stop_if_idle(Instant::now() + IDLE_STOP * 2).await, "a running cluster keeps it up");
    machine.cluster_stopped();
    assert!(machine.stop_if_idle(Instant::now() + IDLE_STOP).await);
    assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
    assert!(!machine.is_up());
    machine.stop().await.unwrap();
    assert_eq!(fake.stops.load(Ordering::SeqCst), 1, "shutdown of a stopped machine does nothing");
}

#[tokio::test]
async fn a_close_leaves_an_idle_cluster_machine_to_the_helper_and_a_busy_one_on() {
    let machine = ClusterMachine::with_dir(Arc::new(Fake::default()), scratch());
    assert!(!machine.free_at_close(), "never brought up: nothing to stop");
    assert_eq!(machine.ensure().await["ok"], true);
    // No idle time at a close: up with no cluster is enough.
    assert!(machine.free_at_close());
    machine.cluster_started();
    assert!(!machine.free_at_close(), "a running cluster keeps it on");
    machine.cluster_stopped();
    let setting_up = machine.busy.lock().await;
    assert!(!machine.free_at_close(), "a setup in flight is left alone, never waited for");
    drop(setting_up);
    machine.stop().await.unwrap();
    assert!(!machine.free_at_close(), "its idle stop came first");
}

/// [`ClusterMachine::stop_free`] of a machine no Ducky uses. A program another test starts holds
/// a copy of the lock's file until it runs (seen on Linux: 28 of 200 looks, 0 of 200 with no
/// program starting), so "another Ducky uses it" is asked again: 20 times at most. Every other
/// answer counts at once.
async fn stop_unused(helper: &ClusterMachine<Arc<Fake>>) -> Answer {
    let used = Answer::Kept("another Ducky uses it".into());
    for _ in 1..20 {
        match helper.stop_free().await {
            answer if answer == used => tokio::time::sleep(Duration::from_millis(50)).await,
            answer => return answer,
        }
    }
    helper.stop_free().await
}

/// The helper after a close, a Ducky that has the machine up beside it, and one opened in the
/// middle of the stop.
#[tokio::test]
async fn the_helper_stops_a_machine_nobody_has_up_and_a_start_waits_for_that() {
    let (fake, dir) = (Arc::new(Fake { stop_ms: 600, ..Fake::default() }), scratch());
    let ducky = || ClusterMachine::with_dir(fake.clone(), dir.clone());
    let (first, helper) = (ducky(), ducky());
    assert_eq!(first.ensure().await["ok"], true);
    assert_eq!(first.ensure().await["ok"], true, "its share is taken once");
    assert_eq!(helper.stop_free().await, Answer::Kept("another Ducky uses it".into()));
    // That Ducky is gone (the OS drops its share), but a cluster still runs on the machine.
    drop(first);
    *fake.nodes_up.lock().unwrap() = "4f1c2d\n".into();
    assert_eq!(stop_unused(&helper).await, Answer::Kept("a cluster runs on it".into()));
    assert_eq!(fake.stops.load(Ordering::SeqCst), 0);
    fake.nodes_up.lock().unwrap().clear();
    let next = ducky();
    let answered = AtomicBool::new(false);
    let closing = async {
        let answer = stop_unused(&helper).await;
        answered.store(true, Ordering::SeqCst);
        answer
    };
    let opened_again = async {
        // The count, not `stopping`: a PC that stood still for the whole stop never saw that one
        // true, and the test waited for ever. An answer without a stop ends the wait too.
        while fake.stops.load(Ordering::SeqCst) == 0 && !answered.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        next.ensure().await
    };
    let (stopped, up) = tokio::join!(closing, opened_again);
    assert_eq!(stopped, Answer::Stopped, "stop_free answered {stopped:?}");
    assert_eq!(up["ok"], true, "{up}");
    assert!(!fake.started_mid_stop.load(Ordering::SeqCst), "the start waited until the machine was off");
    // Its own idle stop gives the share back.
    next.stop().await.unwrap();
    assert_eq!(stop_unused(&helper).await, Answer::Stopped);
}

/// WSL keeps the sandbox VM's disk open beside a running cluster machine: a restore named it
/// to the person as one of their own distros.
#[tokio::test]
async fn an_unused_cluster_machine_goes_off_before_the_vms_disk_is_changed() {
    let (fake, dir) = (Arc::new(Fake::default()), scratch());
    let ducky = || ClusterMachine::with_dir(fake.clone(), dir.clone());
    let machine = ducky();
    assert_eq!(machine.ensure().await["ok"], true);
    machine.cluster_started();
    let busy = machine.make_way().await;
    assert_eq!((&busy, fake.stops.load(Ordering::SeqCst)), (&Answer::Kept(CLUSTER_RUNS.into()), 0));
    assert!(way_made(busy).unwrap_err().contains("Clusters page"), "said before anything is stopped");
    machine.cluster_stopped();
    assert_eq!(machine.make_way().await, Answer::Stopped);
    assert_eq!((machine.is_up(), fake.stops.load(Ordering::SeqCst)), (false, 1));

    // Left up by a Ducky that is gone: this one never brought it up.
    assert_eq!(machine.ensure().await["ok"], true);
    drop(machine);
    let next = ducky();
    *fake.nodes_up.lock().unwrap() = "4f1c2d\n".into();
    assert_eq!(stop_unused(&next).await, Answer::Kept(CLUSTER_RUNS.into()));
    fake.nodes_up.lock().unwrap().clear();
    let mut answer = next.make_way().await;
    for _ in 1..20 {
        if answer != Answer::Kept("another Ducky uses it".into()) {
            break;
        }
        // See `stop_unused`.
        tokio::time::sleep(Duration::from_millis(50)).await;
        answer = next.make_way().await;
    }
    assert_eq!((answer, fake.stops.load(Ordering::SeqCst)), (Answer::Stopped, 2));
    assert!(way_made(Answer::Stopped).is_ok() && way_made(Answer::Failed("no answer".into())).is_ok(), "the swap says what is wrong");
}

#[test]
fn only_duckys_own_cluster_machine_is_asked_to_make_way() {
    let running = ["Ubuntu".to_string(), "podman-uefn-ducky-1a2b3c4d-k8s".into()];
    assert!(own_machine_runs(Some("uefn-ducky-1a2b3c4d-k8s"), &running));
    assert!(!own_machine_runs(Some("uefn-ducky-99999999-k8s"), &running), "another Ducky's");
    assert!(!own_machine_runs(None, &running) && !own_machine_runs(Some("uefn-ducky-1a2b3c4d-k8s"), &running[..1]));
    let data = scratch();
    assert_eq!(kept_name(&data), None, "asking for the name makes none");
    assert!(!data.join("machine-name").exists());
    assert_eq!(kept_name(&data), None);
    let made = machine_name(&data);
    assert_eq!(kept_name(&data), Some(made));
    let _ = std::fs::remove_dir_all(&data);
}

/// A machine another program booted has nothing that keeps it on. What `started` and the script
/// do is tested in `windows`; here: both machines' starts go through them, and no other way
/// takes "already running" for started.
#[test]
fn a_machine_something_else_started_is_kept_on_like_the_sandbox_vm() {
    let windows = include_str!("../../windows.rs");
    let (cluster, vm) = (SOURCE, &windows[..windows.find("\nmod tests {").unwrap()]);
    let start = &cluster[cluster.rfind("    async fn start(&self) -> Result<(), String> {").unwrap()..];
    let start = &start[..start.find("Driver::Lima").unwrap()];
    assert!(start.contains("windows::started(self.podman(self.machine(\"start\"), INIT_SECONDS).await, || windows::keep_on(&name)).await?;"), "{start}");
    assert!(vm.contains("started(self.run(&start_args(&self.name), INIT_SECONDS).await, || keep_on(&self.name)).await"));
    let taken = ["contains(\"already", " running\")"].concat();
    assert_eq!((cluster.matches(&taken).count(), vm.matches(&taken).count()), (0, 1));
    assert_eq!(cluster.matches("self.machine(\"start\")").count(), 1);
}

/// The idle stop only happens if something looks: the watch starts with the machine itself,
/// whichever caller brought it up. Before, only an entry nothing called started it, and
/// an idle machine never stopped.
#[test]
fn every_start_of_the_machine_starts_its_idle_watch() {
    let code = SOURCE;
    let ensure = &code[code.find("    pub async fn ensure(&self) -> Value {").unwrap()..];
    let ensure = &ensure[..ensure.find("\n    }\n").unwrap()];
    let (up, watch) = (ensure.find("self.mark(true);").unwrap(), ensure.find("watch_idle();").unwrap());
    assert!(up < watch, "{ensure}");
    let watch = &code[code.find("fn watch_idle() {").unwrap()..];
    assert!(watch.contains("tokio::time::sleep(IDLE_LOOK).await;") && watch.contains("MACHINE.stop_if_idle(Instant::now()).await;"), "{watch}");
    assert!(watch.contains("new_current_thread()"), "a runtime of its own, not the caller's short-lived one");
    assert!(IDLE_LOOK < IDLE_STOP);
}
