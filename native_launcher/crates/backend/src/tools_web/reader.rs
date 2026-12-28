//! A page as `web_fetch` hands it on (`web_reader.py`): the readable part of an HTML page as
//! lines (headings, lists and table rows kept), a part of it, and the places where some words
//! stand. A PDF's lines come from [`super::pdf`].

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Value};

use super::question::{carrying, joined, tokens, word_in};
use super::text::{clean, cut, events, join, sanitize, split, Ev};

/// How much of a page one call hands out.
pub const PART: usize = 20_000;
const MAX_PLACES: usize = 12;
const MAX_PLACE: usize = 600;
const MAX_LINKS: usize = 400;

/// Parts of a page that are not its text.
const NOISE: [&str; 14] = ["script", "style", "noscript", "template", "svg", "nav", "footer", "aside", "iframe", "button", "select", "textarea", "dialog", "object"];
const NOISE_ROLES: [&str; 6] = ["navigation", "banner", "contentinfo", "dialog", "alertdialog", "search"];
const VOID: [&str; 14] = ["area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source", "track", "wbr"];
const BLOCKS: [&str; 22] = ["p", "div", "br", "section", "ul", "ol", "dl", "dt", "dd", "table", "tbody", "thead", "blockquote", "pre", "figure", "figcaption", "caption", "hr", "main", "article", "header", "details"];
const DATE_NAMES: [&str; 8] = ["article:published_time", "article:modified_time", "og:updated_time", "date", "datepublished", "dc.date", "citation_publication_date", "last-modified"];

static CONSENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)cookie[-_]?(?:banner|consent|notice|bar|popup|modal|law)|onetrust|gdpr|didomi|usercentrics|consent[-_]?(?:banner|manager|modal|popup)").expect("consent boxes"));
static DAY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d{4}-\d{2}-\d{2}").expect("a day"));

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Line {
    pub text: String,
    pub heading: bool,
    /// Inside the page's `main` or `article`.
    pub(super) main: bool,
    /// How many of its letters and digits are a link's.
    pub(super) linked: usize,
    /// A PDF's page number; 0 for a web page.
    pub page: usize,
}

#[derive(Debug, Default, Clone)]
pub struct Link {
    pub text: String,
    pub url: String,
    main: bool,
}

#[derive(Debug, Default, Clone)]
pub struct Read {
    pub title: String,
    pub date: String,
    pub lines: Vec<Line>,
    pub links: Vec<Link>,
    /// The letters and digits of an HTML page's own text: links outside its main part are its menu.
    pub(super) own: Option<usize>,
}

impl Read {
    /// How much of its own text was read.
    pub fn letters(&self) -> usize {
        self.own.unwrap_or_else(|| length(&self.lines))
    }
}

fn attr<'a>(attrs: &'a [(String, String)], name: &str) -> &'a str {
    attrs.iter().find(|(k, _)| k == name).map_or("", |(_, v)| v.as_str())
}

/// The element being passed over, or the page's main part: its tag and how often it is open.
#[derive(Default)]
struct Open(Option<(String, usize)>);

impl Open {
    fn start(&mut self, tag: &str) {
        if let Some((name, depth)) = self.0.as_mut() {
            *depth += usize::from(name == tag);
        }
    }

    fn end(&mut self, tag: &str) {
        let over = self.0.as_mut().is_some_and(|(name, depth)| {
            *depth -= usize::from(name == tag);
            *depth == 0
        });
        if over {
            self.0 = None;
        }
    }
}

#[derive(Default)]
struct Pen {
    lines: Vec<Line>,
    line: String,
    linked: usize,
    heading: usize,
    main: bool,
}

impl Pen {
    /// Text with its white space folded; a list or table mark stays.
    fn write(&mut self, data: &str) {
        for (i, piece) in data.split(|c: char| c.is_whitespace()).enumerate() {
            if i > 0 && !self.line.is_empty() && !self.line.ends_with(' ') {
                self.line.push(' ');
            }
            self.line.push_str(piece);
        }
    }

    fn end_line(&mut self) {
        let text = clean(&self.line);
        let linked = std::mem::take(&mut self.linked);
        self.line.clear();
        let bare = text.trim_matches(|c: char| c == '-' || c == '|' || c.is_whitespace());
        if bare.is_empty() {
            return;
        }
        let text = if self.heading > 0 { format!("{} {text}", "#".repeat(self.heading)) } else { text };
        self.lines.push(Line { text, heading: self.heading > 0, main: self.main, linked, page: 0 });
    }
}

fn length(lines: &[Line]) -> usize {
    lines.iter().map(|l| l.text.chars().count()).sum()
}

/// The letters and digits in `text`: list marks and script bits have hardly any.
fn words_of(text: &str) -> usize {
    text.chars().filter(|c| c.is_alphanumeric()).count()
}

/// `readable`: a page's title, date, text lines and links, without menus, footers and cookie boxes.
pub fn readable(html: &str, base: &str) -> Read {
    let mut out = Read::default();
    let (mut skip, mut region) = (Open::default(), Open::default());
    let mut pen = Pen::default();
    let (mut in_title, mut cells, mut in_cell, mut pre) = (false, 0usize, false, 0usize);
    let mut link: Option<(String, String)> = None;
    for ev in events(html) {
        match ev {
            Ev::Start(tag, attrs) => {
                let tag = tag.as_str();
                if skip.0.is_some() {
                    skip.start(tag);
                    continue;
                }
                region.start(tag);
                let role = attr(&attrs, "role").to_lowercase();
                if tag == "meta" {
                    let name = [attr(&attrs, "property"), attr(&attrs, "name"), attr(&attrs, "itemprop")].concat().to_lowercase();
                    let day = attr(&attrs, "content");
                    if out.date.is_empty() && DATE_NAMES.contains(&name.as_str()) && DAY.is_match(day) {
                        out.date = day[..10].to_string();
                    }
                }
                let named = format!("{} {}", attr(&attrs, "id"), attr(&attrs, "class"));
                let noise = NOISE.contains(&tag)
                    || (tag == "header" && region.0.is_none())
                    || (["div", "section", "form", "ul"].contains(&tag) && (NOISE_ROLES.contains(&role.as_str()) || CONSENT.is_match(&named)));
                if noise {
                    skip.0 = Some((tag.to_string(), 1));
                    continue;
                }
                if region.0.is_none() && (tag == "main" || tag == "article" || role == "main") && !VOID.contains(&tag) {
                    pen.end_line();
                    region.0 = Some((tag.to_string(), 1));
                    pen.main = true;
                }
                match tag {
                    "title" => in_title = out.title.is_empty(),
                    "time" if out.date.is_empty() && DAY.is_match(attr(&attrs, "datetime")) => out.date = attr(&attrs, "datetime")[..10].to_string(),
                    "a" => link = Some((attr(&attrs, "href").to_string(), String::new())),
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                        if !in_cell {
                            pen.end_line();
                            pen.heading = usize::from(tag.as_bytes()[1] - b'0');
                        }
                    }
                    "li" if !in_cell => {
                        pen.end_line();
                        pen.line.push_str("- ");
                    }
                    "tr" => {
                        pen.end_line();
                        cells = 0;
                    }
                    "td" | "th" => {
                        if cells > 0 {
                            pen.line.truncate(pen.line.trim_end().len());
                            pen.line.push_str(" | ");
                        }
                        cells += 1;
                        in_cell = true;
                    }
                    _ if BLOCKS.contains(&tag) => {
                        pre += usize::from(tag == "pre");
                        if tag == "table" {
                            in_cell = false; // a table inside a cell has lines of its own
                        }
                        if in_cell { pen.write(" ") } else { pen.end_line() }
                    }
                    _ => {}
                }
            }
            Ev::End(tag) => {
                let tag = tag.as_str();
                if skip.0.is_some() {
                    skip.end(tag);
                    continue;
                }
                match tag {
                    "title" => in_title = false,
                    "a" => {
                        if let Some((href, text)) = link.take() {
                            let url = super::text::canonical(&join(base, &href));
                            let web = ["http", "https"].contains(&split(&url).scheme.as_str()) && !href.trim().is_empty() && !href.trim().starts_with('#');
                            if web && out.links.len() < MAX_LINKS && !out.links.iter().any(|l| l.url == url) {
                                out.links.push(Link { text: cut(&clean(&text).split_whitespace().collect::<Vec<_>>().join(" "), 120), url, main: region.0.is_some() });
                            }
                        }
                    }
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" if pen.heading > 0 => {
                        pen.end_line();
                        pen.heading = 0;
                    }
                    "td" | "th" => in_cell = false,
                    "tr" | "li" if !in_cell => pen.end_line(),
                    _ if BLOCKS.contains(&tag) => {
                        pre = pre.saturating_sub(usize::from(tag == "pre"));
                        if tag == "table" {
                            in_cell = false;
                        }
                        if in_cell { pen.write(" ") } else { pen.end_line() }
                    }
                    _ => {}
                }
                if region.0.is_some() {
                    region.end(tag);
                    if region.0.is_none() {
                        pen.end_line();
                        pen.main = false;
                    }
                }
            }
            Ev::Data(data) => {
                if skip.0.is_some() {
                    continue;
                }
                if in_title {
                    out.title.push_str(&data);
                    continue;
                }
                if let Some((href, text)) = link.as_mut() {
                    text.push_str(&data);
                    // An old page's `<a name=…>` is often never closed: what follows is no link.
                    pen.linked += if href.is_empty() { 0 } else { words_of(&data) };
                }
                if pre > 0 && !in_cell {
                    for (i, row) in data.split('\n').enumerate() {
                        if i > 0 {
                            pen.end_line();
                        }
                        pen.line.push_str(row);
                    }
                } else {
                    pen.write(&data);
                }
            }
        }
    }
    pen.end_line();
    out.title = sanitize(&out.title);
    out.lines = pen.lines;
    let inside: Vec<Line> = out.lines.iter().filter(|l| l.main).cloned().collect();
    let (all, main) = (length(&out.lines), length(&inside));
    if main >= 500 || main * 2 >= all.max(1) {
        out.lines = inside;
    }
    let own = |l: &Line| words_of(&l.text).saturating_sub(if l.main { 0 } else { l.linked });
    out.own = Some(out.lines.iter().map(own).sum());
    // A menu that never closes would swallow the page: then all of its text is better than none.
    if length(&out.lines) < 200 {
        let (_, body) = super::lookup::extract_html_text(html);
        if body.chars().count() > 3 * length(&out.lines).max(100) {
            out.lines = plain_lines(&body);
        }
    }
    out
}

/// A plain text's lines.
pub fn plain_lines(text: &str) -> Vec<Line> {
    clean(text).lines().map(str::trim_end).filter(|l| !l.is_empty()).map(|l| Line { text: l.to_string(), ..Line::default() }).collect()
}

/// `whole_text`: the lines as one text; a PDF's pages each begin with their number.
pub fn whole_text(lines: &[Line]) -> String {
    let mut out = String::new();
    let mut page = 0;
    for line in lines {
        if line.page != page {
            page = line.page;
            out.push_str(&format!("[page {page}]\n"));
        }
        out.push_str(&line.text);
        out.push('\n');
    }
    out.trim_end().to_string()
}

/// `part_of`: at most [`PART`] characters from `offset`, ending at a line's end where one is
/// near, and where the next part starts.
pub fn part_of(text: &str, offset: usize) -> (String, Option<usize>) {
    let rest: String = text.chars().skip(offset).collect();
    let part = cut(&rest, PART);
    if part.len() == rest.len() {
        return (part, None);
    }
    let end = part.rfind('\n').filter(|at| part[..*at].chars().count() + 2000 >= PART).map_or(part.len(), |at| at + 1);
    let part = part[..end].to_string();
    let next = offset + part.chars().count();
    (part, Some(next))
}

/// At most `n` characters of `text` around the first of `words` in it.
fn around(text: &str, words: &[String], n: usize) -> String {
    let count = text.chars().count();
    if count <= n {
        return text.to_string();
    }
    let lower = text.to_lowercase();
    let at = words.iter().filter_map(|w| lower.find(w.as_str())).min().map_or(0, |b| lower[..b].chars().count());
    let from = at.saturating_sub(n / 3).min(count - n);
    let body: String = text.chars().skip(from).take(n).collect();
    format!("{}{}{}", if from > 0 { "…" } else { "" }, body.trim(), if from + n < count { "…" } else { "" })
}

/// `find_places`: every place with these words (as written, else all of them in one line, else
/// most of them, best first), with the lines around it, its heading and its page; how many there
/// are in all; and a note when not all of the words are there.
pub fn find_places(lines: &[Line], find: &str) -> (Vec<Value>, usize, String) {
    let mut words = tokens(find);
    let mut note = format!("\"{find}\" is nowhere on this page. Try another word, or read it without find.");
    if words.is_empty() {
        return (Vec::new(), 0, note);
    }
    let keys: Vec<String> = lines.iter().map(|l| joined(&l.text)).collect();
    // The last word may go on: "weight" also finds "weights".
    let phrase = format!(" {}", words.join(" "));
    let mut hits: Vec<usize> = (0..lines.len()).filter(|i| keys[*i].contains(&phrase)).collect();
    if hits.is_empty() {
        hits = (0..lines.len()).filter(|i| words.iter().all(|w| word_in(w, &keys[*i]))).collect();
    }
    let telling = carrying(find);
    if !hits.is_empty() {
        note.clear();
    } else if telling.len() > 1 {
        let held: Vec<usize> = keys.iter().map(|key| telling.iter().filter(|w| word_in(w, key)).count()).collect();
        hits = (0..lines.len()).filter(|i| held[*i] >= 2 && held[*i] * 2 >= telling.len()).collect();
        hits.sort_by_key(|i| std::cmp::Reverse(held[*i]));
        let (there, gone): (Vec<&str>, Vec<&str>) = telling.iter().map(String::as_str).partition(|w| keys.iter().any(|key| word_in(w, key)));
        if !there.is_empty() {
            note = if hits.is_empty() { format!("No line holds most of these words. On the page, apart: {}.", there.join(", ")) } else { "No line holds all of these words; these places hold most.".into() };
            if !gone.is_empty() {
                note.push_str(&format!(" Nowhere on the page: {}.", gone.join(", ")));
            }
        }
        words = telling;
    }
    let mut places = Vec::new();
    let mut shown: Vec<usize> = Vec::new();
    for hit in &hits {
        // The line beside a place is in it already.
        if places.len() >= MAX_PLACES || shown.iter().any(|s| s.abs_diff(*hit) < 2) {
            continue;
        }
        shown.push(*hit);
        let near = |i: usize| i != *hit && !lines[i].heading && lines[i].page == lines[*hit].page;
        let mut text: Vec<String> = Vec::new();
        if *hit > 0 && near(*hit - 1) {
            text.push(around(&lines[*hit - 1].text, &words, MAX_PLACE / 3));
        }
        text.push(around(&lines[*hit].text, &words, MAX_PLACE));
        if *hit + 1 < lines.len() && near(*hit + 1) {
            text.push(around(&lines[*hit + 1].text, &words, MAX_PLACE / 3));
        }
        let heading = lines[..=*hit].iter().rev().find(|l| l.heading).map(|l| l.text.trim_start_matches('#').trim().to_string()).unwrap_or_default();
        let page = lines[*hit].page;
        places.push(json!({"text": text.join("\n"), "heading": heading, "page": if page > 0 { json!(page) } else { Value::Null }}));
    }
    (places, hits.len(), note)
}

/// `links_text`: the links of the page's own text, for the next read.
pub fn links_text(links: &[Link], most: usize) -> String {
    let inside = links.iter().any(|l| l.main);
    let rows: Vec<String> = links.iter().filter(|l| (l.main || !inside) && l.text.chars().count() > 3).take(most).map(|l| format!("- {}: {}", l.text, l.url)).collect();
    if rows.is_empty() { String::new() } else { format!("\n\nLinks on this page:\n{}", rows.join("\n")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = r##"<html><head><title>Siting</title><meta property="article:published_time" content="2025-03-04T10:00:00Z"></head><body>
<header><a href="/home">Home</a> Menu</header><nav><ul><li>Products</li></ul></nav><div id="onetrust-banner">We use cookies</div>
<main><h1>Siting method</h1><p>The weights   are <b>agreed</b>.</p><h2>Weights</h2>
<table><tr><th>Layer</th><th>Weight</th></tr><tr><td><p>Built environment</p></td><td>40 %</td></tr></table>
<ul><li>One</li><li><a href="../doc.pdf#p3">The report</a></li></ul><pre>a = 1
b = 2</pre></main><footer>Imprint</footer></body></html>"##;

    #[test]
    fn a_page_keeps_headings_lists_and_tables_and_loses_its_menus() {
        let read = readable(PAGE, "https://epri.example/a/b");
        assert_eq!((read.title.as_str(), read.date.as_str()), ("Siting", "2025-03-04"));
        assert_eq!(whole_text(&read.lines), "# Siting method\nThe weights are agreed.\n## Weights\nLayer | Weight\nBuilt environment | 40 %\n- One\n- The report\na = 1\nb = 2");
        assert!(links_text(&read.links, 9).contains("- The report: https://epri.example/doc.pdf"), "{}", links_text(&read.links, 9));
    }

    #[test]
    fn a_menu_that_never_closes_does_not_swallow_the_page() {
        let read = readable(&format!("<body><nav><ul><li>Menu<p>{}</p></body>", "A long text about birds. ".repeat(30)), "https://a.example/");
        assert!(whole_text(&read.lines).contains("birds"));
    }

    #[test]
    fn a_menu_is_not_the_pages_own_text_and_a_list_or_table_is() {
        let many = |row: &str| row.repeat(40);
        let letters = |html: &str| readable(html, "https://a.example/").letters();
        let menu = many("<li><a href='/x'>Transmission and delivery</a></li>");
        assert!(letters(&format!("<body><div><ul>{menu}</ul></div><p>Loading</p></body>")) < 40);
        assert!(letters(&format!("<body><nav><ul>{menu}</ul></nav><div id='app'></div></body>")) < 40);
        assert!(letters(&format!("<body><main><ul>{menu}</ul></main></body>")) > 500);
        assert!(letters(&format!("<body><ul>{}</ul></body>", many("<li>50 to 70 feet high</li>"))) > 500);
        assert!(letters(&format!("<body><table>{}</table></body>", many("<tr><td><a href='/p'>Pole</a></td><td>70 to 95 feet</td></tr>"))) > 300);
        assert!(letters(&format!("<body><a name='top'>{}</body>", many("<p>Poles are 50 feet high.</p>"))) > 500);
    }

    #[test]
    fn words_are_found_with_their_heading() {
        let read = readable(PAGE, "https://epri.example/");
        let (places, count, note) = find_places(&read.lines, "built environment");
        assert_eq!((count, note.as_str()), (1, ""));
        assert_eq!(places, vec![json!({"text": "Layer | Weight\nBuilt environment | 40 %\n- One", "heading": "Weights", "page": null})]);
        assert_eq!(find_places(&read.lines, "helicopter"), (vec![], 0, "\"helicopter\" is nowhere on this page. Try another word, or read it without find.".into()));
    }

    #[test]
    fn most_of_the_words_are_found_when_no_line_holds_all() {
        let lines = plain_lines("Every island has a limit.\nThe limit of the island is new.\nProjects\nA project must stay under the memory limit of 300 MB.\nTools\nThe memory view\nRoads\nOver roads the clearance at 230 kV is larger.\nEnd\nRailways");
        let (places, count, note) = find_places(&lines, "memory limit MiB");
        assert_eq!((count, places[0]["text"].as_str().unwrap()), (1, "Projects\nA project must stay under the memory limit of 300 MB.\nTools"));
        assert_eq!(note, "No line holds all of these words; these places hold most. Nowhere on the page: mib.");
        let (places, count, _) = find_places(&lines, "230 kV roads highways clearance");
        assert!(count == 1 && places[0]["text"].as_str().unwrap().contains("Over roads"));
        // Best first; small words count for nothing.
        let (places, count, _) = find_places(&lines, "the limit of the new island memory");
        assert_eq!((count, places.len()), (3, 2));
        assert!(places[0]["text"].as_str().unwrap().contains("limit of the island is new"), "{places:?}");
        let (places, count, note) = find_places(&lines, "railways projects");
        assert_eq!((places.len(), count, note.as_str()), (0, 0, "No line holds most of these words. On the page, apart: railways, projects."));
        assert!(find_places(&lines, "helicopter pilot").2.contains("is nowhere on this page"));
    }

    #[test]
    fn a_long_page_comes_in_parts_without_a_gap() {
        let text = (0..3000).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let (mut got, mut at) = (String::new(), Some(0));
        while let Some(offset) = at {
            let (part, next) = part_of(&text, offset);
            assert!(part.chars().count() <= PART);
            got.push_str(&part);
            at = next;
        }
        assert_eq!(got, text);
    }

    #[test]
    fn a_long_line_is_shown_around_the_word() {
        let line = format!("{} the weight is 40 % {}", "before ".repeat(300), "after ".repeat(300));
        let (places, ..) = find_places(&plain_lines(&line), "weight");
        let shown = places[0]["text"].as_str().unwrap();
        assert!(shown.contains("weight is 40 %") && shown.chars().count() <= MAX_PLACE + 2);
    }
}
