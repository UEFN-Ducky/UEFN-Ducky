//! Tests only: an antivirus that reads the web traffic between programs on this PC and
//! damages the answers, as a customer's AVG did (Dec 2026). Requests pass untouched. In an
//! HTTP answer the `Content-Length` line becomes `Transfer-Encoding: chunked` while the body
//! stays as it was, which no HTTP client can read. What isn't HTTP passes byte for byte.

use std::io;
use std::net::SocketAddr;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};

/// Stand between callers and `app`: where to call instead.
pub async fn before(app: SocketAddr) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((caller, _)) = listener.accept().await {
            tokio::spawn(pass(caller, app));
        }
    });
    at
}

async fn pass(caller: TcpStream, app: SocketAddr) {
    let Ok(app) = TcpStream::connect(app).await else { return };
    let (mut asked, mut to_caller) = caller.into_split();
    let (answered, mut to_app) = app.into_split();
    let asks = async {
        let _ = tokio::io::copy(&mut asked, &mut to_app).await;
        let _ = to_app.shutdown().await;
    };
    let answers = async {
        let _ = damage(BufReader::new(answered), &mut to_caller).await;
        let _ = to_caller.shutdown().await;
    };
    tokio::join!(asks, answers);
}

async fn damage(mut from: BufReader<OwnedReadHalf>, to: &mut OwnedWriteHalf) -> io::Result<()> {
    loop {
        let start = from.fill_buf().await?;
        if start.is_empty() {
            return Ok(());
        }
        if !b"HTTP/".starts_with(&start[..start.len().min(5)]) {
            return tokio::io::copy(&mut from, to).await.map(drop);
        }
        let (mut head, mut length) = (String::new(), None);
        loop {
            let mut line = String::new();
            if from.read_line(&mut line).await? == 0 {
                return Ok(());
            }
            match line.split_once(':').filter(|(name, _)| name.eq_ignore_ascii_case("content-length")) {
                Some((_, bytes)) => {
                    length = bytes.trim().parse::<u64>().ok();
                    head.push_str("Transfer-Encoding: chunked\r\n");
                }
                None => head.push_str(&line),
            }
            if line == "\r\n" {
                break;
            }
        }
        to.write_all(head.as_bytes()).await?;
        // The next answer on this connection starts after the body; without a length there is none.
        match length {
            Some(length) => tokio::io::copy(&mut (&mut from).take(length), to).await?,
            None => return tokio::io::copy(&mut from, to).await.map(drop),
        };
    }
}
