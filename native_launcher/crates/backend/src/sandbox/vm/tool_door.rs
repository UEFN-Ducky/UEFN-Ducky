//! The way out for an agent's helm and kubectl where they run on the PC (Windows): a small proxy
//! on 127.0.0.1, alive for one command. Both follow redirects, the addresses inside a
//! repository's index and remote kustomizations by themselves; here each name is looked up and
//! checked, and exactly the checked address is connected to. Refused: this PC and the home network.
//!
//! Go sends `localhost` and 127.x past every proxy, so a server can still point them at this PC.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use reqwest::Url;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

const MAX_HEAD: usize = 64 * 1024;
const WAIT: Duration = Duration::from_secs(15);

tokio::task_local! {
    /// Set around an agent's command; a person's own click has none.
    static AGENTS: ();
}

/// Runs `work` as an agent's: the helm and kubectl it starts get a door.
pub async fn for_an_agent<T>(work: impl Future<Output = T>) -> T {
    AGENTS.scope((), work).await
}

/// Whether `program` gets a door: helm and kubectl of an agent, on a PC without a proxy of the
/// person's in `env`. Never kind, which hands its proxy on to the cluster's nodes.
pub fn wanted(program: &str, env: impl Fn(&str) -> Option<String>) -> bool {
    let own = ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"].iter().any(|key| env(key).is_some_and(|value| !value.trim().is_empty()));
    AGENTS.try_with(|()| ()).is_ok() && matches!(program, "helm" | "kubectl") && !own
}

/// Dropping it closes the door and every connection through it.
pub struct Door {
    at: SocketAddr,
    word: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Door {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Door {
    pub async fn open() -> Result<Self, String> {
        Self::with(|host, port| async move { crate::sandbox::fetch::public_addresses(&host, port).await }).await
    }

    async fn with<F, L>(look_up: L) -> Result<Self, String>
    where
        F: Future<Output = Result<Vec<SocketAddr>, String>> + Send + 'static,
        L: Fn(String, u16) -> F + Send + Sync + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|error| error.to_string())?;
        let at = listener.local_addr().map_err(|error| error.to_string())?;
        // Without the word a walled program of this PC could go out through here.
        let word = crate::api::uuid4();
        let allowed = Arc::new(format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("ducky:{word}"))));
        let look_up = Arc::new(look_up);
        let task = tokio::spawn(async move {
            let mut open = JoinSet::new();
            loop {
                tokio::select! {
                    Ok((client, _)) = listener.accept() => {
                        let (allowed, look_up) = (Arc::clone(&allowed), Arc::clone(&look_up));
                        open.spawn(async move { serve(client, &allowed, &*look_up).await });
                    }
                    Some(_) = open.join_next() => {}
                    else => break,
                }
            }
        });
        Ok(Self { at, word, task })
    }

    /// What the program is started with. git, which kubectl starts for a remote kustomization,
    /// takes no other way than through here either.
    pub fn env(&self) -> Vec<(String, String)> {
        let url = format!("http://ducky:{}@{}", self.word, self.at);
        [("HTTP_PROXY", url.as_str()), ("HTTPS_PROXY", url.as_str()), ("NO_PROXY", "127.0.0.1"), ("GIT_ALLOW_PROTOCOL", "http:https")]
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .to_vec()
    }
}

/// The reason stands in the status line: that is all Go repeats of a proxy's answer.
async fn refuse(mut client: TcpStream, status: u16, why: &str) {
    let why: String = why.chars().map(|c| if c.is_ascii_graphic() || c == ' ' { c } else { '?' }).take(300).collect();
    let _ = client.write_all(format!("HTTP/1.1 {status} {why}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await;
    let _ = client.shutdown().await;
}

async fn serve<F, L>(mut client: TcpStream, allowed: &str, look_up: &L)
where
    F: Future<Output = Result<Vec<SocketAddr>, String>>,
    L: Fn(String, u16) -> F,
{
    let Ok(Some((head, rest))) = tokio::time::timeout(WAIT, read_head(&mut client)).await else { return };
    let mut lines = head.split("\r\n");
    let first: Vec<&str> = lines.next().unwrap_or_default().split(' ').collect();
    let headers: Vec<(&str, &str)> = lines.filter_map(|line| line.split_once(':')).map(|(name, value)| (name, value.trim())).collect();
    if !headers.iter().any(|(name, value)| name.eq_ignore_ascii_case("proxy-authorization") && *value == allowed) {
        return refuse(client, 407, "this door is for Ducky's own tools").await;
    }
    let [method, target, _] = first[..] else { return refuse(client, 400, "not a request").await };
    let tunnel = method == "CONNECT";
    let Some(url) = Url::parse(&if tunnel { format!("https://{target}") } else { target.to_string() }).ok().filter(|url| tunnel || url.scheme() == "http") else {
        return refuse(client, 400, "only http and https go through here").await;
    };
    let (host, port) = (url.host_str().unwrap_or_default().to_string(), url.port_or_known_default().unwrap_or(443));
    let addresses = match look_up(host.clone(), port).await {
        Ok(addresses) => addresses,
        Err(why) => return refuse(client, 403, &why).await,
    };
    let Some(mut server) = connect(&addresses).await else { return refuse(client, 502, &format!("{host} doesn't answer")).await };
    let begun = if tunnel {
        client.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await
    } else {
        // One request for each connection: the next one may be for another server.
        let hop = ["connection", "proxy-connection", "proxy-authorization", "keep-alive"];
        let path = url.query().map_or_else(|| url.path().to_string(), |query| format!("{}?{query}", url.path()));
        let kept: String = headers.iter().filter(|(name, _)| !hop.iter().any(|h| name.eq_ignore_ascii_case(h))).map(|(name, value)| format!("{name}: {value}\r\n")).collect();
        server.write_all(format!("{method} {path} HTTP/1.1\r\n{kept}Connection: close\r\n\r\n").as_bytes()).await
    };
    if begun.is_ok() && server.write_all(&rest).await.is_ok() {
        let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
    }
}

async fn connect(addresses: &[SocketAddr]) -> Option<TcpStream> {
    for address in addresses {
        if let Ok(Ok(server)) = tokio::time::timeout(WAIT, TcpStream::connect(address)).await {
            return Some(server);
        }
    }
    None
}

/// The request's head, and what already came after it.
async fn read_head(client: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut read = Vec::new();
    loop {
        if let Some(end) = read.windows(4).position(|four| four == b"\r\n\r\n") {
            let rest = read.split_off(end + 4);
            read.truncate(end);
            return String::from_utf8(read).ok().map(|head| (head, rest));
        }
        if read.len() > MAX_HEAD || client.read_buf(&mut read).await.ok()? == 0 {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server that answers every request with `answer`; what it was asked.
    async fn server(answer: &'static str) -> (SocketAddr, Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let at = listener.local_addr().unwrap();
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = Arc::clone(&asked);
        tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                if let Some((head, _)) = read_head(&mut client).await {
                    log.lock().unwrap().push(head);
                    let _ = client.write_all(answer.as_bytes()).await;
                }
            }
        });
        (at, asked)
    }

    /// `public.example` is our server; every other name goes by the real rule.
    async fn door(to: SocketAddr) -> Door {
        Door::with(move |host, port| async move {
            if host == "public.example" { Ok(vec![to]) } else { crate::sandbox::fetch::public_addresses(&host, port).await }
        })
        .await
        .unwrap()
    }

    /// Follows nothing by itself: on the way to another host reqwest leaves the door's word out,
    /// and Go signs every request.
    fn client(door: &Door) -> reqwest::Client {
        let through = reqwest::Proxy::all(door.env()[0].1.as_str()).unwrap();
        reqwest::Client::builder().proxy(through).redirect(reqwest::redirect::Policy::none()).build().unwrap()
    }

    async fn raw(door: &Door, request: &str) -> String {
        let mut to = TcpStream::connect(door.at).await.unwrap();
        to.write_all(request.as_bytes()).await.unwrap();
        let mut said = String::new();
        let _ = to.read_to_string(&mut said).await;
        said
    }

    fn sign(door: &Door) -> String {
        format!("Proxy-Authorization: Basic {}\r\n\r\n", base64::engine::general_purpose::STANDARD.encode(format!("ducky:{}", door.word)))
    }

    #[tokio::test]
    async fn a_public_name_passes_and_the_word_stays_here() {
        let (at, asked) = server("HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello").await;
        let door = door(at).await;
        let got = client(&door).get("http://public.example/index.yaml?a=1").send().await.unwrap().text().await.unwrap();
        assert_eq!(got, "hello");
        let head = asked.lock().unwrap()[0].to_lowercase();
        assert!(head.starts_with("get /index.yaml?a=1 http/1.1") && head.contains("host: public.example"), "{head}");
        assert!(!head.contains("proxy-authorization"), "{head}");
        // A tunnel, as for https.
        let mut to = TcpStream::connect(door.at).await.unwrap();
        to.write_all(format!("CONNECT public.example:443 HTTP/1.1\r\n{}", sign(&door)).as_bytes()).await.unwrap();
        assert_eq!(read_head(&mut to).await.unwrap().0, "HTTP/1.1 200 OK");
        to.write_all(b"GET /in-it HTTP/1.1\r\n\r\n").await.unwrap();
        assert!(read_head(&mut to).await.unwrap().0.starts_with("HTTP/1.1 200"));
    }

    #[tokio::test]
    async fn this_pc_and_the_home_network_are_refused_by_name_and_number() {
        let (at, asked) = server("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await;
        let door = door(at).await;
        for target in ["10.254.254.254:443", "2130706433:443", "[::ffff:10.1.2.3]:443", "printer.local:443", &format!("localhost:{}", at.port())] {
            let said = raw(&door, &format!("CONNECT {target} HTTP/1.1\r\n{}", sign(&door))).await;
            assert!(said.starts_with("HTTP/1.1 403 ") && said.contains("home network"), "{target}: {said}");
        }
        let said = raw(&door, &format!("GET http://10.254.254.254/x.tgz HTTP/1.1\r\n{}", sign(&door))).await;
        assert!(said.starts_with("HTTP/1.1 403 10.254.254.254 is an address"), "{said}");
        assert!(asked.lock().unwrap().is_empty(), "nothing was connected");
    }

    #[tokio::test]
    async fn a_redirect_home_is_refused() {
        let (at, asked) = server("HTTP/1.1 302 Found\r\nLocation: http://10.254.254.254/x.tgz\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        let door = door(at).await;
        let sent_on = client(&door).get("http://public.example/x.tgz").send().await.unwrap();
        assert_eq!(sent_on.status().as_u16(), 302);
        let to = sent_on.headers()["location"].to_str().unwrap();
        assert_eq!(client(&door).get(to).send().await.unwrap().status().as_u16(), 403);
        // A client that follows without the word gets no further either.
        assert!(raw(&door, &format!("GET {to} HTTP/1.1\r\n\r\n")).await.starts_with("HTTP/1.1 407 "));
        assert_eq!(asked.lock().unwrap().len(), 1, "only the public server was asked");
    }

    #[tokio::test]
    async fn without_the_word_and_after_the_command_nothing_passes() {
        let (at, asked) = server("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await;
        let door = door(at).await;
        assert!(raw(&door, "CONNECT public.example:443 HTTP/1.1\r\n\r\n").await.starts_with("HTTP/1.1 407 "));
        assert!(asked.lock().unwrap().is_empty());
        let was = door.at;
        drop(door);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(TcpStream::connect(was).await.is_err(), "the door closes with its command");
    }

    #[tokio::test]
    async fn only_an_agents_helm_and_kubectl_get_one_and_the_persons_proxy_stays() {
        let none = |_: &str| None;
        assert!(!wanted("helm", none), "a person's click");
        for_an_agent(async {
            assert!(wanted("helm", none) && wanted("kubectl", none) && !wanted("kind", none));
            assert!(!wanted("helm", |key| (key == "HTTPS_PROXY").then(|| "http://proxy.work:3128".into())));
        })
        .await;
    }
}
