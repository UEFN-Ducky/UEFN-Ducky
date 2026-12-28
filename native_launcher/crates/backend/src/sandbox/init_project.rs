//! Starter container files for a project that has none: a Dockerfile, an ignore file and a
//! Compose file, from what the project's own files say it is.
//!
//! `look` lists the projects in the chat's sandbox, `preview` gives the three files as text,
//! `write` makes the ones that are missing. A file that is there is never changed. A password
//! is never written: the Compose file asks for it as `${DB_PASSWORD}`.

#![allow(clippy::disallowed_methods)] // sync code only: `tab` and `agent` wrap it in spawn_blocking

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::panel::refusal;
use super::{paths, platform_notice};
use crate::api::Api;

type Fields = Map<String, Value>;

/// How deep and how many projects `look` lists.
const DEPTH: usize = 4;
const MAX_PROJECTS: usize = 30;
/// A project file larger than this is not read.
const MAX_READ: u64 = 1024 * 1024;
const SKIP: &[&str] = &["node_modules", "target", "dist", "build", "vendor", "venv", "__pycache__", "bin", "obj"];

/// The names each of the three files may already have; the first is the one written.
const DOCKERFILE: &[&str] = &["Dockerfile", "Containerfile"];
const IGNORE: &[&str] = &[".dockerignore", ".containerignore"];
const COMPOSE: &[&str] = &["compose.yaml", "compose.yml", "docker-compose.yaml", "docker-compose.yml"];

const DATABASES: &[&str] = &["none", "postgres", "mysql", "redis", "mongodb"];

/// The tab's calls; `name` is the panel method.
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    let chat = args.get("chat_id").and_then(Value::as_str).unwrap_or_default().to_string();
    let action = args.get("action").and_then(Value::as_str).unwrap_or_default().to_string();
    let choices = args.get("choices").cloned().unwrap_or(Value::Null);
    run(chat, action, choices).await
}

/// An agent's call; `who` says which chat asks. The choices stand beside `action`.
pub async fn agent(args: Value, who: Value) -> Value {
    let chat = who["conv_id"].as_str().unwrap_or_default().trim().to_string();
    let action = args["action"].as_str().unwrap_or_default().to_string();
    let choices = if args["choices"].is_object() { args["choices"].clone() } else { args };
    run(chat, action, choices).await
}

async fn run(chat: String, action: String, choices: Value) -> Value {
    if let Some(later) = platform_notice::later_here("init_project") {
        return later;
    }
    tokio::task::spawn_blocking(move || match paths::sandbox_dir(&chat, false) {
        Ok(root) => answer(&root, action.trim(), &choices),
        Err(error) => refusal("invalid", error, None),
    })
    .await
    .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

fn answer(root: &Path, action: &str, choices: &Value) -> Value {
    let done = match action {
        "look" => Ok(look(root)),
        "preview" => plan(root, choices).map(|plan| plan.shown()),
        "write" => plan(root, choices).and_then(|plan| plan.write(choices["token"].as_str().unwrap_or_default())),
        other => Err(refusal("invalid", format!("unknown action '{other}'; nothing was written."), Some("Use look, preview or write."))),
    };
    done.unwrap_or_else(|refused| refused)
}

// ---------------------------------------------------------------- what the project is

/// What a Dockerfile needs to know about one language's project.
#[derive(Clone, Debug, PartialEq)]
enum Kind {
    Node { copy: &'static str, install: &'static str, build: bool, prune: bool },
    Python { install: PythonInstall },
    Go { version: String, package: String },
    Rust { bin: Option<String>, locked: bool },
    Java { gradle: bool },
    Dotnet { version: String, project: Option<String> },
    Php { composer: bool, public: bool },
    Static,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum PythonInstall {
    Requirements,
    Uv,
    Project,
    Nothing,
}

#[derive(Clone, Debug)]
struct Found {
    kind: Kind,
    label: &'static str,
    /// The start command, `{port}` standing for the port; empty = the project doesn't say.
    start: String,
    port: u16,
    database: &'static str,
}

impl Found {
    fn start_on(&self, port: u16) -> String {
        self.start.replace("{port}", &port.to_string())
    }
}

/// A plain file (never through a link, which could leave the sandbox).
fn is_file(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|meta| meta.is_file())
}

/// The text of a small plain file, else "".
fn read(path: &Path) -> String {
    let small = path.symlink_metadata().is_ok_and(|meta| meta.is_file() && meta.len() <= MAX_READ);
    if small { std::fs::read_to_string(path).unwrap_or_default() } else { String::new() }
}

/// A name that is safe to write into a Dockerfile line as it is.
fn plain(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('-') && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// The database a project's dependency list names.
fn database_in(text: &str) -> &'static str {
    let low = text.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| low.contains(w));
    if has(&["postgres", "psycopg", "asyncpg", "\"pg\"", "/pgx", "/lib/pq", "npgsql", "pdo_pgsql"]) {
        "postgres"
    } else if has(&["mysql", "mariadb"]) {
        "mysql"
    } else if has(&["mongo"]) {
        "mongodb"
    } else if has(&["redis"]) {
        "redis"
    } else {
        "none"
    }
}

/// What the project in `dir` is, or None when nothing says so.
fn detect(dir: &Path) -> Option<Found> {
    let has = |name: &str| is_file(&dir.join(name));
    if has("package.json") {
        return Some(node(dir));
    }
    if has("go.mod") {
        return Some(go(dir));
    }
    if has("Cargo.toml") {
        return Some(rust(dir));
    }
    if ["pom.xml", "build.gradle", "build.gradle.kts"].iter().any(|n| has(n)) {
        let text = ["pom.xml", "build.gradle", "build.gradle.kts"].map(|n| read(&dir.join(n))).concat();
        return Some(Found { kind: Kind::Java { gradle: !has("pom.xml") }, label: "Java", start: "java -jar app.jar".into(), port: 8080, database: database_in(&text) });
    }
    if let Some(project) = dotnet_project(dir) {
        return Some(dotnet(dir, &project));
    }
    if has("composer.json") || has("index.php") || has("public/index.php") {
        let kind = Kind::Php { composer: has("composer.json"), public: has("public/index.php") };
        return Some(Found { kind, label: "PHP", start: "apache2-foreground".into(), port: 8080, database: database_in(&read(&dir.join("composer.json"))) });
    }
    if ["requirements.txt", "pyproject.toml", "manage.py", "main.py", "app.py"].iter().any(|n| has(n)) {
        return Some(python(dir));
    }
    has("index.html").then(|| Found { kind: Kind::Static, label: "Static site", start: "httpd -f -p {port} -h /srv".into(), port: 8080, database: "none" })
}

fn node(dir: &Path) -> Found {
    let text = read(&dir.join("package.json"));
    let package: Value = serde_json::from_str(&text).unwrap_or_default();
    let script = |name: &str| package["scripts"][name].as_str().is_some_and(|s| !s.trim().is_empty());
    let uses = |name: &str| ["dependencies", "devDependencies"].iter().any(|group| package[*group].get(name).is_some());
    let (copy, install) = if is_file(&dir.join("package-lock.json")) {
        ("package.json package-lock.json", "npm ci")
    } else if is_file(&dir.join("pnpm-lock.yaml")) {
        ("package.json pnpm-lock.yaml", "corepack enable && pnpm install --frozen-lockfile")
    } else if is_file(&dir.join("yarn.lock")) {
        ("package.json yarn.lock", "corepack enable && yarn install --frozen-lockfile")
    } else {
        ("package.json", "npm install")
    };
    let build = script("build");
    let vite = build && uses("vite") && !script("start");
    let main = package["main"].as_str().map(|m| m.trim_start_matches("./").to_string());
    let entry = main.into_iter().chain(["server.js", "index.js", "app.js"].map(String::from)).find(|f| f.split('/').all(plain) && is_file(&dir.join(f)));
    let start = if vite {
        "npx vite preview --host 0.0.0.0 --port {port}".into()
    } else if script("start") {
        "npm start".into()
    } else {
        entry.map(|file| format!("node {file}")).unwrap_or_default()
    };
    Found {
        // Vite's own preview server is a development dependency, so those stay for it.
        kind: Kind::Node { copy, install, build, prune: !vite && install == "npm ci" },
        label: if vite { "Node (Vite)" } else { "Node" },
        start,
        port: if vite { 4173 } else { 3000 },
        database: database_in(&text),
    }
}

fn python(dir: &Path) -> Found {
    let deps = [read(&dir.join("requirements.txt")), read(&dir.join("pyproject.toml"))].concat();
    let low = deps.to_lowercase();
    let install = if is_file(&dir.join("requirements.txt")) {
        PythonInstall::Requirements
    } else if is_file(&dir.join("uv.lock")) {
        PythonInstall::Uv
    } else if is_file(&dir.join("pyproject.toml")) {
        PythonInstall::Project
    } else {
        PythonInstall::Nothing
    };
    let file = ["main.py", "app.py", "server.py", "app/main.py", "src/main.py"].into_iter().find(|f| is_file(&dir.join(f)));
    let module = file.unwrap_or("main.py").trim_end_matches(".py").replace('/', ".");
    let source = file.map(|f| read(&dir.join(f))).unwrap_or_default();
    let (label, start, port) = if is_file(&dir.join("manage.py")) {
        ("Python (Django)", "python manage.py runserver 0.0.0.0:{port}".to_string(), 8000)
    } else if low.contains("fastapi") {
        // `api = FastAPI(...)`: the name before the `=`.
        let app = source.lines().find_map(|l| l.split_once("= FastAPI(").or_else(|| l.split_once("=FastAPI(")).map(|(name, _)| name.trim().to_string()));
        let app = app.filter(|a| plain(a)).unwrap_or_else(|| "app".into());
        ("Python (FastAPI)", format!("uvicorn {module}:{app} --host 0.0.0.0 --port {{port}}"), 8000)
    } else if low.contains("flask") {
        ("Python (Flask)", format!("flask --app {module} run --host 0.0.0.0 --port {{port}}"), 5000)
    } else if low.contains("streamlit") {
        ("Python (Streamlit)", format!("streamlit run {} --server.address 0.0.0.0 --server.port {{port}}", file.unwrap_or("app.py")), 8501)
    } else {
        ("Python", file.map(|f| format!("python {f}")).unwrap_or_default(), 8000)
    };
    Found { kind: Kind::Python { install }, label, start, port, database: database_in(&deps) }
}

fn go(dir: &Path) -> Found {
    let text = read(&dir.join("go.mod"));
    let version = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("go "))
        .map(|v| v.trim().split('.').take(2).collect::<Vec<_>>().join("."))
        .filter(|v| v.starts_with("1.") && v[2..].bytes().all(|b| b.is_ascii_digit()) && v.len() > 2)
        .unwrap_or_else(|| "1.25".into());
    let commands: Vec<String> = std::fs::read_dir(dir.join("cmd"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| plain(n))
        .collect();
    let package = match commands.as_slice() {
        [one] if !is_file(&dir.join("main.go")) => format!("./cmd/{one}"),
        _ => ".".into(),
    };
    Found { kind: Kind::Go { version, package }, label: "Go", start: "app".into(), port: 8080, database: database_in(&text) }
}

fn rust(dir: &Path) -> Found {
    let text = read(&dir.join("Cargo.toml"));
    // The first `name` of [[bin]], else of [package].
    let name_in = |wanted: &str| {
        let mut section = String::new();
        text.lines().map(str::trim).find_map(|line| {
            if line.starts_with('[') {
                section = line.split('#').next().unwrap_or_default().trim().to_string();
                return None;
            }
            let (key, value) = line.split_once('=')?;
            let value = value.split('#').next().unwrap_or_default().trim().trim_matches('"');
            (section == wanted && key.trim() == "name" && plain(value)).then(|| value.to_string())
        })
    };
    let bin = name_in("[[bin]]").or_else(|| name_in("[package]"));
    let start = if bin.is_some() { "app".into() } else { String::new() };
    Found { kind: Kind::Rust { bin, locked: is_file(&dir.join("Cargo.lock")) }, label: "Rust", start, port: 8080, database: database_in(&text) }
}

/// The project file's name in `dir` (the first by name).
fn dotnet_project(dir: &Path) -> Option<String> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut names: Vec<String> = entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".csproj") || n.ends_with(".fsproj")).collect();
    names.sort();
    names.into_iter().find(|n| is_file(&dir.join(n)))
}

fn dotnet(dir: &Path, project: &str) -> Found {
    let text = read(&dir.join(project));
    let tag = |name: &str| {
        let (_, rest) = text.split_once(&format!("<{name}>"))?;
        rest.split_once('<').map(|(value, _)| value.trim().to_string())
    };
    let version = tag("TargetFramework")
        .and_then(|t| t.strip_prefix("net").map(|v| v.split('-').next().unwrap_or_default().to_string()))
        .filter(|v| v.split_once('.').is_some_and(|(a, b)| [a, b].iter().all(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))))
        .unwrap_or_else(|| "9.0".into());
    let stem = project.rsplit_once('.').map_or(project, |(stem, _)| stem);
    let dll = tag("AssemblyName").filter(|n| plain(n)).unwrap_or_else(|| stem.to_string());
    let start = if plain(&dll) { format!("dotnet {dll}.dll") } else { String::new() };
    let project = Some(project.to_string()).filter(|p| plain(p));
    Found { kind: Kind::Dotnet { version, project }, label: ".NET", start, port: 8080, database: database_in(&text) }
}

// ---------------------------------------------------------------- the three files

/// `start` as a Dockerfile's CMD: the program itself, or a shell when it is a shell line.
fn cmd(start: &str) -> Vec<String> {
    let shell = start.contains(|c: char| "\"'\\$&|;<>*?()`{}~#".contains(c)) || start.split_whitespace().next().is_some_and(|w| w.contains('='));
    if shell {
        vec!["sh".into(), "-c".into(), start.into()]
    } else {
        start.split_whitespace().map(String::from).collect()
    }
}

/// Is something listening on `port`? With what the image has.
fn health(kind: &Kind, port: u16) -> Vec<String> {
    match kind {
        Kind::Python { .. } => vec!["python".into(), "-c".into(), format!("import socket; socket.create_connection(('127.0.0.1', {port}), 2).close()")],
        Kind::Rust { .. } => vec!["bash".into(), "-c".into(), format!("</dev/tcp/127.0.0.1/{port}")],
        Kind::Php { .. } => vec!["php".into(), "-r".into(), format!("exit(@fsockopen('127.0.0.1', {port}) ? 0 : 1);")],
        _ => vec!["nc".into(), "-z".into(), "127.0.0.1".into(), port.to_string()],
    }
}

fn dockerfile(kind: &Kind, start: &str, port: u16, database: &str) -> String {
    const ALPINE_USER: &str = "RUN adduser -D -H app";
    let body = match kind {
        Kind::Node { copy, install, build, prune } => {
            let mut text = format!("FROM node:24-alpine AS build\nWORKDIR /app\nCOPY {copy} ./\nRUN {install}\nCOPY . .\n");
            if *build {
                text += "RUN npm run build\n";
            }
            if *prune {
                text += "RUN npm prune --omit=dev --ignore-scripts\n";
            }
            text + &format!("\nFROM node:24-alpine\nENV NODE_ENV=production PORT={port}\nWORKDIR /app\nCOPY --from=build --chown=node:node /app ./\nUSER node\n")
        }
        Kind::Python { install } => {
            let install = match install {
                PythonInstall::Requirements => "COPY requirements.txt ./\nRUN pip install --no-cache-dir -r requirements.txt\n",
                PythonInstall::Uv => "ENV UV_PROJECT_ENVIRONMENT=/venv\nCOPY pyproject.toml uv.lock ./\nRUN pip install --no-cache-dir uv && uv sync --frozen --no-dev --no-install-project\n",
                PythonInstall::Project => "COPY . .\nRUN pip install --no-cache-dir .\n",
                PythonInstall::Nothing => "",
            };
            format!(
                "FROM python:3.13-slim AS build\nRUN python -m venv /venv\nENV PATH=/venv/bin:$PATH\nWORKDIR /app\n{install}\nFROM python:3.13-slim\nENV PATH=/venv/bin:$PATH PYTHONUNBUFFERED=1 PORT={port}\nRUN useradd --create-home app\nWORKDIR /app\nCOPY --from=build /venv /venv\nCOPY --chown=app:app . .\nUSER app\n"
            )
        }
        Kind::Go { version, package } => format!(
            "FROM golang:{version}-alpine AS build\nWORKDIR /src\nCOPY go.* ./\nRUN go mod download\nCOPY . .\nRUN CGO_ENABLED=0 go build -o /out/app {package}\n\nFROM alpine:3.22\nENV PORT={port}\n{ALPINE_USER}\nWORKDIR /app\nCOPY --from=build /out/app /usr/local/bin/app\nUSER app\n"
        ),
        Kind::Rust { bin, locked } => {
            let locked = if *locked { " --locked" } else { "" };
            // Without a name to go by, every program is copied and the start command picks one.
            let copy = match bin {
                Some(bin) => format!("COPY --from=build /src/target/release/{bin} /usr/local/bin/app\n"),
                None => "COPY --from=build /out/ /usr/local/bin/\n".into(),
            };
            let gather = if bin.is_some() { "" } else { "RUN mkdir /out && find target/release -maxdepth 1 -type f -executable -exec cp {} /out/ ';'\n" };
            format!(
                "FROM rust:1-slim-bookworm AS build\nWORKDIR /src\nCOPY . .\nRUN cargo build --release{locked}\n{gather}\nFROM debian:bookworm-slim\nENV PORT={port}\nRUN useradd --create-home app\nWORKDIR /app\n{copy}USER app\n"
            )
        }
        Kind::Java { gradle } => {
            let (image, build, out) = if *gradle { ("gradle:8-jdk21", "gradle --no-daemon assemble", "build/libs") } else { ("maven:3-eclipse-temurin-21", "mvn -q -B package -DskipTests", "target") };
            format!(
                "FROM {image} AS build\nWORKDIR /src\nCOPY . .\nRUN {build}\nRUN cp \"$(ls {out}/*.jar | grep -v -e -plain -e -sources -e -javadoc | head -n 1)\" /app.jar\n\nFROM eclipse-temurin:21-jre-alpine\nENV PORT={port} SERVER_PORT={port}\n{ALPINE_USER}\nWORKDIR /app\nCOPY --from=build /app.jar app.jar\nUSER app\n"
            )
        }
        Kind::Dotnet { version, project } => {
            let project = project.as_deref().map(|p| format!(" {p}")).unwrap_or_default();
            format!(
                "FROM mcr.microsoft.com/dotnet/sdk:{version}-alpine AS build\nWORKDIR /src\nCOPY . .\nRUN dotnet publish{project} -c Release -o /out -p:UseAppHost=false\n\nFROM mcr.microsoft.com/dotnet/aspnet:{version}-alpine\nENV PORT={port} ASPNETCORE_HTTP_PORTS={port}\nWORKDIR /app\nCOPY --from=build /out ./\nUSER app\n"
            )
        }
        Kind::Php { composer, public } => {
            let first = if *composer { "FROM composer:2 AS build\nWORKDIR /app\nCOPY . .\nRUN composer install --no-dev --no-interaction --ignore-platform-reqs\n\n" } else { "" };
            let copy = if *composer { "COPY --from=build --chown=www-data:www-data /app ./" } else { "COPY --chown=www-data:www-data . ." };
            let driver = match database {
                "postgres" => "RUN apt-get update && apt-get install -y --no-install-recommends libpq-dev && docker-php-ext-install pdo_pgsql && rm -rf /var/lib/apt/lists/*\n",
                "mysql" => "RUN docker-php-ext-install pdo_mysql mysqli\n",
                _ => "",
            };
            let folder = if *public { "/var/www/html/public" } else { "/var/www/html" };
            format!(
                "{first}FROM php:8.4-apache\n{driver}RUN sed -i 's/^Listen 80$/Listen {port}/' /etc/apache2/ports.conf && sed -i -e 's/:80>/:{port}>/' -e 's|/var/www/html|{folder}|' /etc/apache2/sites-available/000-default.conf\nWORKDIR /var/www/html\n{copy}\nUSER www-data\n"
            )
        }
        Kind::Static => "FROM busybox:1.37\nWORKDIR /srv\nCOPY . .\nUSER 1000:1000\n".into(),
    };
    format!("{body}EXPOSE {port}\nHEALTHCHECK --interval=10s --timeout=3s --start-period=20s CMD {}\nCMD {}\n", json!(health(kind, port)), json!(cmd(start)))
}

fn ignore_file(kind: &Kind) -> String {
    let own: &[&str] = match kind {
        Kind::Node { .. } => &["node_modules", "dist", ".next", "coverage", "npm-debug.log*"],
        Kind::Python { .. } => &["__pycache__", "*.pyc", ".venv", "venv", ".pytest_cache"],
        Kind::Go { .. } => &["*.test", "*.out"],
        Kind::Rust { .. } => &["target"],
        Kind::Java { .. } => &["target", "build", ".gradle"],
        Kind::Dotnet { .. } => &["**/bin", "**/obj"],
        Kind::Php { .. } => &["vendor"],
        Kind::Static => &["node_modules"],
    };
    let mut lines = vec![".git", ".gitignore", ".env", ".env.*", "!.env.example", "*.pem", "*.key", ".vscode", ".idea"];
    lines.extend(own);
    lines.extend(DOCKERFILE.iter().chain(IGNORE).chain(COMPOSE));
    lines.join("\n") + "\n"
}

/// The password as the Compose file asks for it: from the shell or an `.env` file, never written here.
const PASSWORD: &str = "${DB_PASSWORD:?Set DB_PASSWORD in a .env file beside this one}";

struct Service {
    image: &'static str,
    /// The variable the app reads its address from, and the address.
    address: (&'static str, String),
    env: Vec<(&'static str, &'static str)>,
    command: &'static [&'static str],
    test: &'static [&'static str],
    data: &'static str,
}

fn database_service(name: &str) -> Option<Service> {
    let url = |scheme: &str, rest: &str| format!("{scheme}://app:{PASSWORD}@db:{rest}");
    Some(match name {
        "postgres" => Service {
            image: "postgres:17-alpine",
            address: ("DATABASE_URL", url("postgres", "5432/app")),
            env: vec![("POSTGRES_USER", "app"), ("POSTGRES_DB", "app"), ("POSTGRES_PASSWORD", PASSWORD)],
            command: &[],
            test: &["pg_isready", "-U", "app"],
            data: "/var/lib/postgresql/data",
        },
        "mysql" => Service {
            image: "mysql:8.4",
            address: ("DATABASE_URL", url("mysql", "3306/app")),
            env: vec![("MYSQL_USER", "app"), ("MYSQL_DATABASE", "app"), ("MYSQL_PASSWORD", PASSWORD), ("MYSQL_RANDOM_ROOT_PASSWORD", "yes")],
            command: &[],
            test: &["mysqladmin", "ping", "-h", "127.0.0.1"],
            data: "/var/lib/mysql",
        },
        "redis" => Service {
            image: "redis:8-alpine",
            address: ("REDIS_URL", "redis://db:6379".into()),
            env: vec![],
            command: &["redis-server", "--appendonly", "yes"],
            test: &["redis-cli", "ping"],
            data: "/data",
        },
        "mongodb" => Service {
            image: "mongo:8",
            address: ("MONGODB_URI", url("mongodb", "27017/app?authSource=admin")),
            env: vec![("MONGO_INITDB_ROOT_USERNAME", "app"), ("MONGO_INITDB_ROOT_PASSWORD", PASSWORD)],
            command: &[],
            test: &["mongosh", "--quiet", "--eval", "db.runCommand('ping').ok"],
            data: "/data/db",
        },
        _ => return None,
    })
}

fn compose_file(kind: &Kind, port: u16, database: &str) -> String {
    // JSON strings and lists are YAML too, and quote whatever needs it.
    let test = |command: Vec<String>| json!(std::iter::once("CMD".to_string()).chain(command).collect::<Vec<_>>()).to_string();
    let mut text = format!("services:\n  app:\n    build:\n      context: .\n    ports:\n      - \"{port}:{port}\"\n    environment:\n      PORT: \"{port}\"\n");
    let db = database_service(database);
    if let Some(db) = &db {
        text += &format!("      {}: {}\n    depends_on:\n      db:\n        condition: service_healthy\n", db.address.0, json!(db.address.1));
    }
    text += &format!("    healthcheck:\n      test: {}\n      interval: 10s\n      timeout: 3s\n      retries: 5\n      start_period: 20s\n    restart: on-failure\n", test(health(kind, port)));
    if let Some(db) = &db {
        text += &format!("  db:\n    image: {}\n", db.image);
        if !db.command.is_empty() {
            text += &format!("    command: {}\n", json!(db.command));
        }
        if !db.env.is_empty() {
            text += "    environment:\n";
            for (name, value) in &db.env {
                text += &format!("      {name}: {}\n", json!(value));
            }
        }
        text += &format!("    volumes:\n      - db-data:{}\n", db.data);
        text += &format!("    healthcheck:\n      test: {}\n      interval: 5s\n      timeout: 3s\n      retries: 10\n      start_period: 20s\n    restart: on-failure\n", test(db.test.iter().map(|s| s.to_string()).collect()));
        text += "volumes:\n  db-data: {}\n";
    }
    text
}

// ---------------------------------------------------------------- look, preview, write

/// `path` as the page shows it: `/` between its parts, from the sandbox's folder.
fn shown(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/")
}

/// The name one of the three files already has in `dir`. A link or folder of that name counts.
fn existing(dir: &Path, names: &[&'static str]) -> Option<&'static str> {
    names.iter().copied().find(|name| dir.join(name).symlink_metadata().is_ok())
}

fn look(root: &Path) -> Value {
    let (mut projects, mut truncated) = (Vec::new(), false);
    let mut dirs = std::collections::VecDeque::from([(root.join("work"), 0usize)]);
    while let Some((dir, depth)) = dirs.pop_front() {
        if let Some(found) = detect(&dir) {
            if projects.len() == MAX_PROJECTS {
                truncated = true;
                break;
            }
            let there: Vec<&str> = [DOCKERFILE, IGNORE, COMPOSE].iter().filter_map(|names| existing(&dir, names)).collect();
            projects.push(json!({
                "folder": shown(root, &dir), "label": found.label, "start": found.start_on(found.port),
                "port": found.port, "database": found.database, "existing": there,
            }));
            continue;
        }
        if depth == DEPTH {
            continue;
        }
        let mut below: Vec<PathBuf> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            // `file_type` doesn't follow a link, so one is never entered.
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter(|e| e.file_name().to_str().is_some_and(|n| !n.starts_with('.') && !SKIP.contains(&n)))
            .map(|e| e.path())
            .collect();
        below.sort();
        dirs.extend(below.into_iter().map(|path| (path, depth + 1)));
    }
    json!({"ok": true, "projects": projects, "databases": DATABASES, "truncated": truncated})
}

struct Planned {
    name: &'static str,
    text: String,
    /// The file that stands in its place already.
    there: Option<&'static str>,
}

struct Plan {
    dir: PathBuf,
    folder: String,
    label: &'static str,
    files: Vec<Planned>,
    notes: Vec<String>,
}

/// The project folder the choices name, inside `root`.
fn project_dir(root: &Path, folder: &str) -> Result<PathBuf, Value> {
    let folder = folder.trim();
    let bad = folder.is_empty() || Path::new(folder).is_absolute() || folder.contains(':') || folder.starts_with(['/', '\\']) || folder.split(['/', '\\']).any(|p| p == "..");
    let dir = root.join(folder);
    if bad || !paths::is_inside(&dir, root) {
        return Err(refusal("forbidden", format!("'{folder}' is not a folder inside this chat's sandbox; nothing was written."), Some("Name one like work/app.")));
    }
    if !dir.is_dir() {
        return Err(refusal("not_found", format!("There is no folder {folder} in this sandbox."), None));
    }
    Ok(dir)
}

fn plan(root: &Path, choices: &Value) -> Result<Plan, Value> {
    let invalid = |error: String| refusal("invalid", error, None);
    let folder = choices["folder"].as_str().unwrap_or_default();
    let dir = project_dir(root, folder)?;
    let Some(found) = detect(&dir) else {
        return Err(refusal(
            "not_found",
            format!("Nothing in {folder} says what kind of project it is; nothing was written."),
            Some("Ducky knows Node, Python, Go, Rust, Java, .NET, PHP and a site with an index.html."),
        ));
    };
    let port = match &choices["port"] {
        Value::Null => found.port,
        given => {
            let number = given.as_u64().or_else(|| given.as_str().and_then(|s| s.trim().parse().ok()));
            // The app runs as a normal user, which may not open a lower port everywhere.
            number.and_then(|n| u16::try_from(n).ok()).filter(|n| *n >= 1024).ok_or_else(|| invalid(format!("The port must be a number from 1024 to 65535, not {given}.")))?
        }
    };
    let start = match choices["start"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        Some(start) => start.to_string(),
        None => found.start_on(port),
    };
    if start.is_empty() {
        return Err(refusal("needs_start", format!("{folder} doesn't say how it starts."), Some("Give its start command, like: node server.js")));
    }
    if start.len() > 500 || start.contains(char::is_control) {
        return Err(invalid("The start command must be one line of at most 500 characters.".into()));
    }
    let database = match choices["database"].as_str().filter(|d| !d.is_empty()) {
        None => found.database,
        Some(asked) => DATABASES.iter().copied().find(|d| *d == asked).ok_or_else(|| invalid(format!("Unknown database '{asked}' (use {}).", DATABASES.join(", "))))?,
    };
    let texts = [(DOCKERFILE, dockerfile(&found.kind, &start, port, database)), (IGNORE, ignore_file(&found.kind)), (COMPOSE, compose_file(&found.kind, port, database))];
    let files: Vec<Planned> = texts.into_iter().map(|(names, text)| Planned { name: names[0], text, there: existing(&dir, names) }).collect();
    let mut notes: Vec<String> = files.iter().filter_map(|f| f.there).map(|name| format!("{name} is there already and stays as it is.")).collect();
    if matches!(database, "postgres" | "mysql" | "mongodb") {
        notes.push("The database password is not in the files: put DB_PASSWORD=<your password> in a .env file beside compose.yaml. Letters and digits only, as it is part of an address.".into());
    }
    if found.label == "Python (Django)" || found.label == "Python (Flask)" {
        notes.push("The start command is the framework's development server; use gunicorn or uvicorn for real traffic.".into());
    }
    Ok(Plan { folder: shown(root, &dir), dir, label: found.label, files, notes })
}

impl Plan {
    /// Stands for exactly these texts in this folder: `write` refuses another.
    fn token(&self) -> String {
        let all = self.files.iter().fold(self.folder.clone(), |all, f| format!("{all}\n{}\n{}", f.name, f.text));
        Sha256::digest(all.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
    }

    fn shown(&self) -> Value {
        let files: Vec<Value> = self.files.iter().map(|f| json!({"name": f.name, "text": f.text, "exists": f.there.is_some()})).collect();
        json!({"ok": true, "folder": self.folder, "label": self.label, "files": files, "notes": self.notes, "token": self.token()})
    }

    /// Writes the files that are missing. `token`: the preview's, or "" to write without one.
    fn write(&self, token: &str) -> Result<Value, Value> {
        if !token.is_empty() && token != self.token() {
            return Err(refusal("stale", "The project changed since the preview; nothing was written.".into(), Some("Look at the files again, then write them.")));
        }
        let (mut written, mut kept) = (Vec::new(), Vec::new());
        for file in &self.files {
            if let Some(there) = file.there {
                kept.push(there);
                continue;
            }
            // `create_new` never opens a file that is there, one made since the check included.
            let made = std::fs::OpenOptions::new().write(true).create_new(true).open(self.dir.join(file.name));
            match made.and_then(|mut out| out.write_all(file.text.as_bytes())) {
                Ok(()) => written.push(file.name),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => kept.push(file.name),
                Err(error) => {
                    let mut out = refusal("unknown", format!("{} could not be written: {error}", file.name), None);
                    out["written"] = json!(written);
                    return Err(out);
                }
            }
        }
        Ok(json!({"ok": true, "folder": self.folder, "written": written, "kept": kept, "notes": self.notes}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::{build_checks, stack_check, vm::build};

    fn sandbox(files: &[(&str, &str)]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("ducky-init-{}", crate::api::uuid4()));
        std::fs::create_dir_all(root.join("work/app")).unwrap();
        for (name, text) in files {
            let path = root.join("work/app").join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        root
    }

    fn text(preview: &Value, name: &str) -> String {
        let files = preview["files"].as_array().unwrap_or_else(|| panic!("{preview}"));
        files.iter().find(|f| f["name"] == name).unwrap()["text"].as_str().unwrap().to_string()
    }

    /// The Compose text as `config --format json` would give it: ports and volumes long-form.
    fn resolved(text: &str) -> Value {
        let mut model: Value = serde_norway::from_str(text).unwrap();
        for service in model["services"].as_object_mut().unwrap().values_mut() {
            for port in service.get_mut("ports").and_then(Value::as_array_mut).into_iter().flatten() {
                let (published, target) = port.as_str().unwrap().split_once(':').unwrap();
                *port = json!({"mode": "ingress", "target": target.parse::<u16>().unwrap(), "published": published, "protocol": "tcp"});
            }
            for volume in service.get_mut("volumes").and_then(Value::as_array_mut).into_iter().flatten() {
                let (source, target) = volume.as_str().unwrap().split_once(':').unwrap();
                *volume = json!({"type": "volume", "source": source, "target": target, "volume": {}});
            }
        }
        model
    }

    type Project = (&'static str, &'static [(&'static str, &'static str)], u64, &'static str);

    const PROJECTS: &[Project] = &[
        ("Node", &[("package.json", r#"{"scripts":{"start":"node server.js"},"dependencies":{"pg":"8"}}"#), ("package-lock.json", "{}")], 3000, r#"CMD ["npm","start"]"#),
        ("Python (FastAPI)", &[("requirements.txt", "fastapi[standard]\n"), ("main.py", "from fastapi import FastAPI\napi = FastAPI()\n")], 8000, r#"CMD ["uvicorn","main:api","--host","0.0.0.0","--port","8000"]"#),
        ("Go", &[("go.mod", "module shop\n\ngo 1.24.2\n"), ("cmd/shop/main.go", "package main")], 8080, r#"CMD ["app"]"#),
        ("Rust", &[("Cargo.toml", "[package]\nname = \"shop\"\n"), ("Cargo.lock", "")], 8080, r#"CMD ["app"]"#),
        ("Java", &[("pom.xml", "<project/>")], 8080, r#"CMD ["java","-jar","app.jar"]"#),
        (".NET", &[("Shop.csproj", "<Project><PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup></Project>")], 8080, r#"CMD ["dotnet","Shop.dll"]"#),
        ("PHP", &[("composer.json", "{}"), ("public/index.php", "<?php")], 8080, r#"CMD ["apache2-foreground"]"#),
        ("Static site", &[("index.html", "<h1>hi</h1>")], 8080, r#"CMD ["httpd","-f","-p","8080","-h","/srv"]"#),
    ];

    #[test]
    fn every_language_gets_files_that_pass_our_own_checks() {
        for (label, files, port, start) in PROJECTS {
            let root = sandbox(files);
            let seen = look(&root);
            assert_eq!(seen["projects"][0]["label"], *label);
            assert_eq!(seen["projects"][0]["folder"], "work/app");
            assert_eq!(seen["projects"][0]["port"], *port, "{label}");
            for database in DATABASES {
                let preview = answer(&root, "preview", &json!({"folder": "work/app", "database": database}));
                let docker = text(&preview, "Dockerfile");
                assert!(docker.contains(start), "{label}: {docker}");
                assert_eq!(build_checks::check(&docker), Vec::<String>::new(), "{label}: {docker}");
                assert_eq!(build::preflight(&docker, "linux/amd64"), Vec::<String>::new());
                let bases = build::base_images(&docker);
                assert!(!bases.is_empty() && bases.iter().all(|b| b.contains(':') && !b.ends_with(":latest")), "{bases:?}");
                let user = docker.lines().rfind(|l| l.starts_with("USER ")).unwrap_or_default();
                assert!(!user.is_empty() && !user.contains("root"), "{label}: {user}");
                assert!(docker.contains("\nHEALTHCHECK "), "{label}");
                assert!(text(&preview, ".dockerignore").lines().any(|l| l == ".env"));
                let model = resolved(&text(&preview, "compose.yaml"));
                stack_check::check_compose(&model, &root, &[]).unwrap_or_else(|why| panic!("{label} {database}: {why}"));
                assert_eq!(model["services"].get("db").is_some(), *database != "none");
            }
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn a_vite_project_gets_two_stages_and_port_4173() {
        let root = sandbox(&[("package.json", r#"{"scripts":{"dev":"vite","build":"vite build"},"devDependencies":{"vite":"7"}}"#), ("index.html", "")]);
        let preview = answer(&root, "preview", &json!({"folder": "work/app"}));
        let docker = text(&preview, "Dockerfile");
        assert_eq!(docker.lines().filter(|l| l.starts_with("FROM ")).count(), 2);
        assert!(docker.contains("EXPOSE 4173") && docker.contains("RUN npm run build") && !docker.contains("prune"), "{docker}");
        assert!(text(&preview, "compose.yaml").contains("\"4173:4173\""));
        // Another port reaches the start command the project was given.
        let other = answer(&root, "preview", &json!({"folder": "work/app", "port": "5000"}));
        assert!(text(&other, "Dockerfile").contains(r#""--port","5000""#));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_existing_file_stays() {
        let root = sandbox(&[("index.html", ""), ("Dockerfile", "FROM mine"), ("docker-compose.yml", "services: {}")]);
        let dir = root.join("work/app");
        let choices = json!({"folder": "work/app"});
        let preview = answer(&root, "preview", &choices);
        assert_eq!(preview["files"][0]["exists"], true);
        assert!(!dir.join(".dockerignore").exists(), "a preview writes nothing");
        let done = answer(&root, "write", &choices);
        assert_eq!(done["written"], json!([".dockerignore"]));
        assert_eq!(done["kept"], json!(["Dockerfile", "docker-compose.yml"]));
        assert_eq!(std::fs::read_to_string(dir.join("Dockerfile")).unwrap(), "FROM mine");
        assert!(!dir.join("compose.yaml").exists(), "it would win over the person's docker-compose.yml");
        assert_eq!(answer(&root, "write", &choices)["written"], json!([]), "a second write changes nothing");

        // A file made between the look and the write.
        let late = sandbox(&[("index.html", "")]);
        let plan = plan(&late, &choices).unwrap();
        std::fs::write(late.join("work/app/Dockerfile"), "FROM late").unwrap();
        assert_eq!(plan.write("").unwrap()["kept"], json!(["Dockerfile"]));
        assert_eq!(std::fs::read_to_string(late.join("work/app/Dockerfile")).unwrap(), "FROM late");
        for root in [root, late] {
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn a_password_is_asked_for_and_never_written() {
        let root = sandbox(&[("index.html", "")]);
        for database in ["postgres", "mysql", "mongodb"] {
            let preview = answer(&root, "preview", &json!({"folder": "work/app", "database": database}));
            let model: Value = serde_norway::from_str(&text(&preview, "compose.yaml")).unwrap();
            for (_, service) in model["services"].as_object().unwrap() {
                for (name, value) in service["environment"].as_object().unwrap() {
                    if name.ends_with("_PASSWORD") && name != "MYSQL_RANDOM_ROOT_PASSWORD" {
                        assert_eq!(value, PASSWORD);
                    }
                }
            }
            assert!(preview["notes"].to_string().contains("DB_PASSWORD"));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn what_was_shown_is_what_is_written() {
        let root = sandbox(&[("package.json", r#"{"scripts":{"start":"node a.js"}}"#)]);
        let preview = answer(&root, "preview", &json!({"folder": "work/app"}));
        let choices = json!({"folder": "work/app", "token": preview["token"]});
        std::fs::write(root.join("work/app/package-lock.json"), "{}").unwrap();
        assert_eq!(answer(&root, "write", &choices)["code"], "stale");
        assert!(!root.join("work/app/Dockerfile").exists());
        std::fs::remove_file(root.join("work/app/package-lock.json")).unwrap();
        assert_eq!(answer(&root, "write", &choices)["written"], json!(["Dockerfile", ".dockerignore", "compose.yaml"]));
        assert_eq!(std::fs::read_to_string(root.join("work/app/Dockerfile")).unwrap(), text(&preview, "Dockerfile"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn bad_choices_write_nothing() {
        let root = sandbox(&[("package.json", "{}")]);
        std::fs::create_dir_all(root.join("work/empty")).unwrap();
        for (choices, code) in [
            (json!({"folder": "../other"}), "forbidden"),
            (json!({"folder": "/etc"}), "forbidden"),
            (json!({"folder": ""}), "forbidden"),
            (json!({"folder": "work/none"}), "not_found"),
            (json!({"folder": "work/empty"}), "not_found"),
            (json!({"folder": "work/app"}), "needs_start"),
            (json!({"folder": "work/app", "start": "a\nUSER root"}), "invalid"),
            (json!({"folder": "work/app", "start": "node a.js", "port": 80}), "invalid"),
            (json!({"folder": "work/app", "start": "node a.js", "database": "oracle"}), "invalid"),
        ] {
            assert_eq!(answer(&root, "write", &choices)["code"], code, "{choices}");
        }
        assert_eq!(answer(&root, "nope", &Value::Null)["code"], "invalid");
        assert!(!root.join("work/app/Dockerfile").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_shell_line_runs_in_a_shell() {
        assert_eq!(cmd("node server.js"), ["node", "server.js"]);
        assert_eq!(cmd("npm run migrate && npm start"), ["sh", "-c", "npm run migrate && npm start"]);
        assert_eq!(cmd("MODE=prod node a.js"), ["sh", "-c", "MODE=prod node a.js"]);
    }
}
