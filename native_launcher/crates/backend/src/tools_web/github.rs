//! `web_github` (`web_github.py`): public GitHub repositories, pull requests and files,
//! read from api.github.com and raw.githubusercontent.com without signing in (the hourly
//! limit for unsigned requests applies). Everything returned is fenced as web data.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Value};

use super::net;
use super::text::{cut, fence, quote, sanitize, split, urlencode};
use super::Ctx;
use crate::store::pyjson::{pystr, truthy};

const HOSTS: [&str; 2] = ["api.github.com", "raw.githubusercontent.com"];
const API: &str = "https://api.github.com";
const RAW: &str = "https://raw.githubusercontent.com";
const MAX_CALLS: u32 = 24;
const MAX_README: usize = 30_000;
const MAX_FILE: usize = 60_000;
const MAX_BODY: usize = 12_000;
const MAX_COMMENT: usize = 1_500;
const ACTIONS: [&str; 6] = ["search", "repo", "files", "read", "prs", "pr"];

static REPO: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_.-]{1,100}/[A-Za-z0-9_.-]{1,100}$").expect("repo names"));

#[derive(Default)]
pub struct Ask {
    pub action: String,
    pub query: String,
    pub repo: String,
    pub number: i64,
    pub path: String,
    pub r#ref: String,
    pub state: String,
}

/// `split_repo`: ("owner/name", pull number or 0) from a name, a github.com link or a PR link.
pub fn split_repo(value: &str) -> (String, i64) {
    let mut raw = value.trim().trim_end_matches('/').to_string();
    if let Some(stripped) = raw.strip_suffix(".git") {
        raw = stripped.to_string();
    }
    if REPO.is_match(&raw) {
        return (raw, 0);
    }
    if !raw.contains("://") && raw.to_lowercase().starts_with("github.com/") {
        raw = format!("https://{raw}");
    }
    let parts = split(&raw);
    if !["github.com", "www.github.com"].contains(&parts.hostname().as_str()) {
        return (String::new(), 0);
    }
    let segs: Vec<&str> = parts.path.split('/').filter(|s| !s.is_empty()).collect();
    if segs.len() < 2 {
        return (String::new(), 0);
    }
    let repo = format!("{}/{}", segs[0], segs[1].strip_suffix(".git").unwrap_or(segs[1]));
    let mut number = 0;
    if segs.len() >= 4 && ["pull", "pulls", "issues"].contains(&segs[2]) && !segs[3].is_empty() && segs[3].chars().all(|c| c.is_ascii_digit()) {
        number = segs[3].parse().unwrap_or(0);
    }
    if REPO.is_match(&repo) {
        (repo, number)
    } else {
        (String::new(), 0)
    }
}

/// `time.strftime("%H:%M", time.localtime(at))`, through SQLite's local time.
fn local_hm(at: i64) -> String {
    let read = || -> rusqlite::Result<String> { rusqlite::Connection::open_in_memory()?.query_row("SELECT strftime('%H:%M', ?1, 'unixepoch', 'localtime')", [at], |r| r.get(0)) };
    read().unwrap_or_else(|_| "later".into())
}

/// `_get`: one read, as JSON or (raw) text; the error is shown to the agent.
async fn get(url: &str, raw: bool, limit: usize) -> Result<Value, String> {
    let headers = [
        ("Accept", if raw { "application/vnd.github.raw" } else { "application/vnd.github+json" }.to_string()),
        ("X-GitHub-Api-Version", "2022-11-28".to_string()),
        // A generic client name: nothing about the person goes out.
        ("User-Agent", "UEFN-Ducky".to_string()),
    ];
    let resp = match net::request(url, &HOSTS, "GET", None, &headers, limit, 20.0).await {
        Ok(resp) => resp,
        Err(e) if e.contains("too large") => return Err("That file is too big to read here.".into()),
        Err(e) => return Err(format!("GitHub didn't answer: {e}")),
    };
    if resp.status == 404 {
        return Err("Not found on GitHub (wrong name, a private repo, or a deleted branch).".into());
    }
    if [403, 429].contains(&resp.status) && resp.headers.get("x-ratelimit-remaining").map(String::as_str) == Some("0") {
        let reset = resp.headers.get("x-ratelimit-reset").cloned().unwrap_or_default();
        let when = if !reset.is_empty() && reset.chars().all(|c| c.is_ascii_digit()) { local_hm(reset.parse().unwrap_or(0)) } else { "later".into() };
        return Err(format!("GitHub's limit for unsigned requests is used up; it resets at {when}."));
    }
    if resp.status >= 400 {
        return Err(format!("GitHub answered http {}.", resp.status));
    }
    let text = String::from_utf8_lossy(&resp.body).into_owned();
    if raw {
        return Ok(Value::String(text));
    }
    serde_json::from_str(&text).map_err(|_| "GitHub sent something that isn't JSON.".to_string())
}

/// `str(d.get(key, default))`.
fn s(v: &Value, key: &str, default: &str) -> String {
    v.get(key).map_or_else(|| default.to_string(), pystr)
}

/// `str(d.get(key) or "")`.
fn so(v: &Value, key: &str) -> String {
    v.get(key).filter(|x| truthy(x)).map(pystr).unwrap_or_default()
}

fn row(title: &str, url: &str, snippet: &str) -> Value {
    json!({"title": cut(&sanitize(title), 200), "url": url, "snippet": cut(&sanitize(snippet), 400)})
}

fn lines_of(rows: &[Value]) -> String {
    rows.iter().map(|r| format!("{}\n{}\n{}", pystr(&r["title"]), pystr(&r["url"]), pystr(&r["snippet"]))).collect::<Vec<_>>().join("\n")
}

fn need_repo(repo: &str) -> Result<String, String> {
    let (name, _) = split_repo(repo);
    if name.is_empty() {
        return Err("Pass repo as \"owner/name\" or a github.com link.".into());
    }
    Ok(name)
}

fn items(v: &Value) -> Vec<Value> {
    v.as_array().into_iter().flatten().filter(|x| x.is_object()).cloned().collect()
}

async fn search(query: &str) -> Result<Value, String> {
    let q = cut(&sanitize(query), 256);
    if q.is_empty() {
        return Err("Pass query: words or an exact repo name in quotes.".into());
    }
    let data = get(&format!("{API}/search/repositories?{}", urlencode(&[("q", &q), ("per_page", "8")])), false, 3_000_000).await?;
    let mut rows = Vec::new();
    for item in items(&data["items"]) {
        let mut bits = vec![so(&item, "description").trim().to_string(), format!("★ {}", s(&item, "stargazers_count", "0")), format!("updated {}", cut(&so(&item, "pushed_at"), 10))];
        if truthy(&item["fork"]) {
            bits.push("fork".into());
        }
        let bits: Vec<String> = bits.into_iter().filter(|b| !b.is_empty()).collect();
        rows.push(row(&so(&item, "full_name"), &so(&item, "html_url"), &bits.join(" · ")));
    }
    let lines = lines_of(&rows);
    let total = data.get("total_count").cloned().unwrap_or(json!(rows.len()));
    Ok(json!({"query": q, "results": rows, "total": total, "text": fence(if lines.is_empty() { "No repositories found." } else { &lines }), "next": "Open the right one with web_github(action='repo', repo='owner/name')."}))
}

async fn repo(repo: &str) -> Result<Value, String> {
    let name = need_repo(repo)?;
    let meta = get(&format!("{API}/repos/{name}"), false, 3_000_000).await?;
    let readme = get(&format!("{API}/repos/{name}/readme"), true, 3_000_000).await.map(|v| pystr(&v)).unwrap_or_default();
    let top = get(&format!("{API}/repos/{name}/contents"), false, 3_000_000).await.unwrap_or(json!([]));
    let entries: Vec<String> = items(&top).iter().map(|e| format!("{}{}", s(e, "name", "None"), if e["type"] == "dir" { "/" } else { "" })).collect();
    let topics: Vec<String> = meta["topics"].as_array().into_iter().flatten().map(pystr).collect();
    let facts = [
        format!("Repository: {}", s(&meta, "full_name", "None")),
        format!("Description: {}", so(&meta, "description")),
        format!(
            "Default branch: {} · ★ {} · forks {} · open issues+PRs {} · updated {}",
            s(&meta, "default_branch", "None"),
            s(&meta, "stargazers_count", "0"),
            s(&meta, "forks_count", "0"),
            s(&meta, "open_issues_count", "0"),
            cut(&so(&meta, "pushed_at"), 10)
        ),
        format!("Topics: {}", topics.join(", ")),
        format!("Top level: {}", entries.iter().take(80).cloned().collect::<Vec<_>>().join(", ")),
        "README:".into(),
        cut(&readme, MAX_README),
    ];
    let title = so(&meta, "full_name");
    Ok(json!({
        "title": if title.is_empty() { name } else { title },
        "url": so(&meta, "html_url"),
        "excerpt": cut(&sanitize(&so(&meta, "description")), 300),
        "default_branch": meta.get("default_branch").cloned().unwrap_or(Value::Null),
        "files": entries.iter().take(200).collect::<Vec<_>>(),
        "text": fence(&facts.join("\n")),
        "next": "List folders with action='files', read a file with action='read', see pull requests with action='prs'.",
    }))
}

async fn files(repo_arg: &str, path: &str, r#ref: &str) -> Result<Value, String> {
    let name = need_repo(repo_arg)?;
    let clean = path.trim_matches('/');
    let mut url = format!("{API}/repos/{name}/contents/{}", quote(clean));
    if !r#ref.is_empty() {
        url = format!("{url}?{}", urlencode(&[("ref", r#ref)]));
    }
    let data = get(&url, false, 3_000_000).await?;
    if data.is_object() {
        return read(repo_arg, path, r#ref).await;
    }
    let entries: Vec<Value> = items(&data).iter().map(|e| json!({"name": e.get("name"), "path": e.get("path"), "type": e.get("type"), "size": e.get("size")})).collect();
    let lines: Vec<String> = entries
        .iter()
        .map(|e| {
            let size = if truthy(&e["size"]) { pystr(&e["size"]) } else { String::new() };
            format!("{}{}  {}", pystr(&e["path"]), if e["type"] == "dir" { "/" } else { "" }, size).trim_end().to_string()
        })
        .collect();
    let joined = lines.join("\n");
    Ok(json!({
        "title": format!("{name}/{clean}"),
        "url": format!("https://github.com/{name}/tree/{}/{clean}", if r#ref.is_empty() { "HEAD" } else { r#ref }),
        "entries": entries.iter().take(300).collect::<Vec<_>>(),
        "text": fence(if joined.is_empty() { "(empty folder)" } else { &joined }),
    }))
}

async fn read(repo: &str, path: &str, r#ref: &str) -> Result<Value, String> {
    let name = need_repo(repo)?;
    let clean = path.trim_matches('/');
    if clean.is_empty() {
        return Err("Pass path: the file to read, e.g. src/main.rs.".into());
    }
    let at = if r#ref.is_empty() { "HEAD" } else { r#ref };
    let text = pystr(&get(&format!("{RAW}/{name}/{}/{}", quote(at), quote(clean)), true, 2_000_000).await?);
    let lines = text.matches('\n').count() + 1;
    let long = text.chars().count() > MAX_FILE;
    let shown = format!("{}{}", cut(&text, MAX_FILE), if long { "\n… (cut here: the file is longer)" } else { "" });
    Ok(json!({
        "title": format!("{name}/{clean}"),
        "url": format!("https://github.com/{name}/blob/{at}/{clean}"),
        "lines": lines, "truncated": long, "excerpt": format!("{lines} lines"),
        "text": fence(&shown),
    }))
}

async fn prs(repo: &str, query: &str, state: &str) -> Result<Value, String> {
    let name = need_repo(repo)?;
    let state = if ["open", "closed", "all"].contains(&state) { state } else { "all" };
    let list = if !query.trim().is_empty() {
        let q = format!("repo:{name} is:pr {}{}", cut(&sanitize(query), 200), if state == "all" { String::new() } else { format!(" is:{state}") });
        let data = get(&format!("{API}/search/issues?{}", urlencode(&[("q", &q), ("per_page", "30")])), false, 3_000_000).await?;
        data["items"].clone()
    } else {
        get(&format!("{API}/repos/{name}/pulls?{}", urlencode(&[("state", state), ("per_page", "30"), ("sort", "updated"), ("direction", "desc")])), false, 3_000_000).await?
    };
    let mut rows = Vec::new();
    for pr in items(&list) {
        let user = s(&pr["user"], "login", "");
        let merged = truthy(&pr["merged_at"]) || truthy(&pr["pull_request"]["merged_at"]);
        let status = if merged { "merged".to_string() } else { so(&pr, "state") };
        rows.push(row(&format!("#{} {}", s(&pr, "number", "None"), so(&pr, "title")), &so(&pr, "html_url"), &format!("{status} · by {user} · updated {}", cut(&so(&pr, "updated_at"), 10))));
    }
    let lines = lines_of(&rows);
    Ok(json!({
        "title": format!("{name} pull requests"), "url": format!("https://github.com/{name}/pulls"), "results": rows,
        "text": fence(if lines.is_empty() { "No pull requests found." } else { &lines }),
        "next": "Open one with web_github(action='pr', repo=..., number=N).",
    }))
}

async fn pr(repo: &str, number: i64) -> Result<Value, String> {
    let (name, from_link) = split_repo(repo);
    if name.is_empty() {
        return Err("Pass repo as \"owner/name\" or a github.com pull request link.".into());
    }
    let number = if number != 0 { number } else { from_link };
    if number <= 0 {
        return Err("Pass number: the pull request number.".into());
    }
    let pr = get(&format!("{API}/repos/{name}/pulls/{number}"), false, 3_000_000).await?;
    let changed_rows = get(&format!("{API}/repos/{name}/pulls/{number}/files?per_page=100"), false, 3_000_000).await?;
    let comments = get(&format!("{API}/repos/{name}/issues/{number}/comments?per_page=20"), false, 3_000_000).await.unwrap_or(json!([]));
    let head = if pr["head"].is_object() { pr["head"].clone() } else { json!({}) };
    let head_repo = Some(so(&head["repo"], "full_name")).filter(|r| !r.is_empty()).unwrap_or_else(|| name.clone());
    let changed: Vec<Value> = items(&changed_rows).iter().map(|f| json!({"path": f.get("filename"), "status": f.get("status"), "additions": f.get("additions"), "deletions": f.get("deletions")})).collect();
    let status = if truthy(&pr["merged_at"]) { "merged".to_string() } else { so(&pr, "state") };
    let mut facts = vec![
        format!("#{number} {}", so(&pr, "title")),
        format!(
            "By {} · {status} · opened {} · +{} -{} in {} files",
            s(&pr["user"], "login", ""),
            cut(&so(&pr, "created_at"), 10),
            s(&pr, "additions", "0"),
            s(&pr, "deletions", "0"),
            s(&pr, "changed_files", &changed.len().to_string())
        ),
        format!("Head: {head_repo} branch {} at {}", s(&head, "ref", ""), s(&head, "sha", "")),
        "Description:".into(),
        cut(&so(&pr, "body"), MAX_BODY),
        "Changed files:".into(),
    ];
    facts.extend(changed.iter().map(|c| format!("{} {} (+{} -{})", pystr(&c["status"]), pystr(&c["path"]), pystr(&c["additions"]), pystr(&c["deletions"]))));
    for c in items(&comments) {
        facts.push(format!("Comment by {} on {}:", s(&c["user"], "login", ""), cut(&so(&c, "created_at"), 10)));
        facts.push(cut(&so(&c, "body"), MAX_COMMENT));
    }
    Ok(json!({
        "title": format!("#{number} {}", cut(&sanitize(&so(&pr, "title")), 200)),
        "url": so(&pr, "html_url"), "state": status,
        "head": {"repo": head_repo, "ref": head.get("ref"), "sha": head.get("sha")},
        "changed_files": changed.iter().take(100).collect::<Vec<_>>(),
        "excerpt": cut(&sanitize(&so(&pr, "body")), 300),
        "text": fence(&facts.join("\n")),
        "next": format!("Read a changed file with web_github(action='read', repo='{head_repo}', path=<path>, ref='{}').", s(&head, "sha", "")),
    }))
}

/// `run_github`.
pub async fn run_github(ask: &Ask, ctx: &mut Ctx, granted: bool) -> Value {
    let act = ask.action.trim().to_lowercase();
    if !ACTIONS.contains(&act.as_str()) {
        return json!({"ok": false, "error": format!("action must be one of: {}.", ACTIONS.join(", "))});
    }
    if let Some(blocked) = super::permission_block(ctx, granted).await {
        return blocked;
    }
    if let Some(limited) = ctx.charge("github", MAX_CALLS) {
        return json!({"ok": false, "error": limited});
    }
    let r#ref = cut(&sanitize(&ask.r#ref), 200);
    let out = match act.as_str() {
        "search" => search(&ask.query).await,
        "repo" => repo(&ask.repo).await,
        "files" => files(&ask.repo, &ask.path, &r#ref).await,
        "read" => read(&ask.repo, &ask.path, &r#ref).await,
        "prs" => prs(&ask.repo, &ask.query, &ask.state).await,
        _ => pr(&ask.repo, ask.number).await,
    };
    match out {
        Ok(Value::Object(fields)) => {
            let mut answer = serde_json::Map::new();
            answer.insert("ok".into(), json!(true));
            answer.insert("action".into(), json!(act));
            answer.extend(fields);
            Value::Object(answer)
        }
        Ok(_) => json!({"ok": false, "error": "GitHub sent something that isn't JSON."}),
        Err(error) => json!({"ok": false, "error": error}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_names_come_from_names_and_links() {
        assert_eq!(split_repo("owner/name.git"), ("owner/name".into(), 0));
        assert_eq!(split_repo("github.com/o/r/pull/12/files"), ("o/r".into(), 12));
        assert_eq!(split_repo("https://example.com/o/r"), (String::new(), 0));
    }
}
