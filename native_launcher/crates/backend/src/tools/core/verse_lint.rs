//! `verse_lint.py`: the findings-only heuristic Verse linter `workspace_write_file` attaches
//! to a `.verse` write (effect specifiers, reserved bindings, missing `using`, known bad
//! APIs). Never blocks a write; false negatives are fine, false positives kept low.
//!
//! Rust's regex has no lookbehind: each `(?<![...])` of Python's is [`finds`], which drops
//! a match after one of those characters and searches again one character on, as Python's
//! scan does.

use std::collections::{BTreeSet, HashSet};
use std::ops::Range;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde_json::{json, Value};

use crate::files::diff::splitlines;

const EFFECT_SPECIFIERS: [&str; 7] = ["transacts", "computes", "decides", "converges", "reads", "varies", "suspends"];
const SHADOW_BUILTINS: [&str; 23] = [
    "Distance", "DistanceSquared", "Dot", "Cross", "Normalize", "Lerp", "Sqrt", "Sin", "Cos", "Tan", "Floor", "Ceil", "Round", "Int", "Min", "Max",
    "Clamp", "Print", "Sleep", "Exp", "Log", "Pow", "Abs",
];
const KEYWORDS: [&str; 32] = [
    "if", "for", "case", "loop", "else", "then", "do", "block", "spawn", "branch", "sync", "race", "rush", "defer", "return", "not", "and", "or",
    "set", "var", "using", "module", "class", "struct", "enum", "interface", "external", "array", "map", "option", "tuple", "logic",
];

fn rx(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid lint pattern")
}

macro_rules! pattern {
    ($name:ident, $source:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| rx($source));
    };
}

pattern!(SIG_RE, r"^(\s*)([A-Za-z_]\w*)((?:<\w+>)*)\((.*)\)((?:<\w+>)*)\s*:\s*([^=]+?)\s*=(.*)$");
pattern!(CLASS_RE, r":=\s*(?:<\w+>\s*)*class\b");
pattern!(SIG_START_RE, r"^\s*([A-Za-z_]\w*)(?:<\w+>)*\(");
pattern!(FIELD_CALL_RE, r"^\s*(?:var\s+)?[A-Za-z_]\w*(?:<\w+>)*\s*:\s*[^=]+=\s*([A-Z]\w*(?:\.\w+)*)\(");
pattern!(USING_RE, r"^\s*using\s*\{\s*([^}]*?)\s*\}");
pattern!(ARRAY_BLOCK_RE, r"\barray\s*:\s*$");
pattern!(ARCHETYPE_HEADER_RE, r"^\s*[A-Za-z_]\w*\s*:\s*$");
pattern!(IF_HEAD_RE, r"\bif\s*:\s*$");
pattern!(IF_PAREN_RE, r"\bif\s*\(");
pattern!(THEN_ELSE_RE, r"^\s*(?:then|else)\s*:");
pattern!(SET_RE, r"\bset\s+[A-Za-z_]");
pattern!(INT_DIV_RE, r":=\s*([A-Za-z_]\w*|\d+)\s*/\s*([A-Za-z_]\w*|\d+)\s*$");
pattern!(EFFECT_RE, r"<(\w+)>");
pattern!(C_COMMENT_RE, r"//|/\*");
pattern!(TOSTRING_RE, r"\bToString\(\s*([A-Za-z_]\w*)\s*\)");
pattern!(UI_TOKEN_RE, r"\b(text_block|canvas|stack_box|color_block|texture_block)\b");
pattern!(IF_ELSE_HEAD_RE, r"^\s*(?:if\s*\(.*\)|else\s+if\s*\(.*\)|else)\s*:\s*$");
pattern!(LONE_BRACES_RE, r"^\s*\{\s*\}\s*$");
pattern!(MODULE_DECL_RE, r":=\s*(?:<\w+>\s*)*module\b");
pattern!(CONCRETE_SUBTYPE_RE, r"concrete_subtype\s*\(\s*(\w+)\s*\)");
pattern!(IDENT_RE, r"^[A-Za-z_]\w*$");
const FORTNITE_UI_USING: &str = "/Fortnite.com/UI";

/// `_UNDERSCORE_RES`: (pattern, characters it may not follow).
static UNDERSCORE_RES: LazyLock<Vec<(Regex, &str)>> =
    LazyLock::new(|| vec![(rx(r"\bfor\s*\(\s*_\s*:"), ""), (rx(r"_\s*:="), "."), (rx(r"\(\s*_\s*,"), ""), (rx(r",\s*_\s*\)"), "")]);
static SHADOW_RE: LazyLock<Regex> = LazyLock::new(|| {
    let mut names = SHADOW_BUILTINS.to_vec();
    names.sort();
    rx(&format!(r"(?:var\s+)?({})\s*:", names.join("|")))
});

/// (token pattern, text some `using` path must hold, the path to add).
const USING_RULES: &[(&str, &str, &str)] = &[
    (r"\bcollision_point\b", "/Verse.org/SceneGraph", "/Verse.org/SceneGraph"),
    (r"\bFindSweepHits\b", "/Verse.org/SceneGraph", "/Verse.org/SceneGraph"),
    (r"\bmesh_component\b", "/Verse.org/SceneGraph", "/Verse.org/SceneGraph"),
    (r"\bentity\s*\{", "/Verse.org/SceneGraph", "/Verse.org/SceneGraph"),
    // Only the entity extension needs SceneGraph; a creative_device's own bare
    // GetSimulationEntity[] compiles without it (verified 42.40).
    (r"\.\s*GetSimulationEntity\b", "/Verse.org/SceneGraph", "/Verse.org/SceneGraph"),
    // Bare GetPlayspace() is a creative_device method and needs no import.
    (r"\bfort_playspace\b", "/Fortnite.com/Playspaces", "/Fortnite.com/Playspaces"),
    (r"\bGetPlayspaceForEntity\b", "/Fortnite.com/Playspaces", "/Fortnite.com/Playspaces"),
    (r"\bfort_character\b", "/Fortnite.com/Characters", "/Fortnite.com/Characters"),
    (r"\bGetFortCharacter\b", "/Fortnite.com/Characters", "/Fortnite.com/Characters"),
    (r"\bcreative_device\b", "/Fortnite.com/Devices", "/Fortnite.com/Devices"),
    (r"\bvector3\s*\{", "SpatialMath", "/Verse.org/SpatialMath"),
    (r"\btransform\s*\{", "SpatialMath", "/Verse.org/SpatialMath"),
    (r"\bGetPlayerInput\b", "/Verse.org/Input", "/Verse.org/Input"),
    (r"\binput_action\b", "/Verse.org/Input", "/Verse.org/Input"),
    (r"\bTouchMapping\b", "/Verse.org/Input/UI", "/Verse.org/Input/UI"),
    (r"\bPointerSelect\b", "/Verse.org/Input/UI", "/Verse.org/Input/UI"),
    (r"\bPointerZoom\b", "/Verse.org/Input/UI", "/Verse.org/Input/UI"),
    (r"\banimation_sequence\b", "/Verse.org/Assets", "/Verse.org/Assets"),
    (r"\bcolor\s*\{", "/Verse.org/Colors", "/Verse.org/Colors"),
    // 42.30 conversations (LLM NPCs), abilities and held items.
    (r"\bpersona_component\b", "/UnrealEngine.com/Conversations", "/UnrealEngine.com/Conversations"),
    (r"\bprompt_binding_definition\b", "/UnrealEngine.com/Conversations", "/UnrealEngine.com/Conversations"),
    (r"\bSetConversationTarget\b", "/UnrealEngine.com/Conversations", "/UnrealEngine.com/Conversations"),
    (r"\bvoice_channel\b", "/Verse.org/Chat", "/Verse.org/Chat"),
    (r"\bhas_voice_member_info\b", "/Verse.org/Chat", "/Verse.org/Chat"),
    (r"\bagent_group\s*\(", "/Verse.org/AgentGroup", "/Verse.org/AgentGroup"),
    (r"\bnpc_behavior\b", "/Fortnite.com/AI", "/Fortnite.com/AI"),
    (r"\bfort_template_ability\b", "/Fortnite.com/Abilities", "/Fortnite.com/Abilities"),
    (r"\bfort_target_query_affiliation\b", "/Fortnite.com/Abilities", "/Fortnite.com/Abilities"),
    (r"\bheld_item_template\b", "/Fortnite.com/Armory", "/Fortnite.com/Armory"),
    // 42.40 text chat channels and ability types.
    (r"\btext_channel\b", "/Verse.org/Chat", "/Verse.org/Chat"),
    (r"\bhas_text_member_info\b", "/Verse.org/Chat", "/Verse.org/Chat"),
    (r"\btext_message_style\b", "/Verse.org/Chat", "/Verse.org/Chat"),
    (r"\bGetTextChannels\b", "/Verse.org/Chat", "/Verse.org/Chat"),
    (r"\bNamedColors\.", "/Verse.org/Colors", "/Verse.org/Colors"),
    (r"\bfort_self_ability_target_query\b", "/Fortnite.com/Abilities", "/Fortnite.com/Abilities"),
    (r"\bfort_attribute_modifier\b", "/Fortnite.com/Abilities", "/Fortnite.com/Abilities"),
];
static USING_RES: LazyLock<Vec<(Regex, &str, &str)>> = LazyLock::new(|| USING_RULES.iter().map(|(p, n, path)| (rx(p), *n, *path)).collect());

/// (pattern, message, fix, severity).
const BAD_API_RULES: &[(&str, &str, &str, &str)] = &[
    (r"\w*Timer\w*\.Reset\(\s*\)", "`timer_device.Reset()` with no agent does not exist.", "Use `ResetForAll()` (or `Reset(Agent)` for one agent).", "error"),
    (
        r"\bMoveToLocation\(",
        "`MoveToLocation` does not exist.",
        "Use `MoveTo[]` on the navigatable from `fort_character`, or a Verse Scene Graph movement component.",
        "error",
    ),
    (r"\bLog10\(", "`Log10` does not exist in Verse.", "Use `Log(X, ?Base := 10.0)`.", "error"),
    // 42.30: Epic's conversations template page shows calls that are not in the digest (E3506).
    (
        r"\.AppendToPersonality\s*\(",
        "`persona_component` has no `AppendToPersonality` (42.30 digest).",
        "Build the whole personality as one `<localizes>` message first, then `if (Persona.SetPersonality[Msg]) {}`.",
        "error",
    ),
    (
        r"\.RegisterPromptBinding\s*\(",
        "`ai_session` has no `RegisterPromptBinding` (42.30 digest).",
        "Use `Session.RegisterAction(Definition, Required, response_struct, Callback)`; it returns a `cancelable`.",
        "error",
    ),
    (r"\bResponseType\s*:=", "`prompt_binding_definition` has only `Name` and `Description`.", "Pass the response struct as `RegisterAction`'s third argument instead.", "error"),
    // 42.30 ability template changes.
    (r"\bfort_template_ability\s*\(", "`fort_template_ability` is no longer parametric (42.30).", "Specialize it directly: `my_ability := class(fort_template_ability):`.", "error"),
    (
        r"\bfort_target_query_affiliation\.Any\b",
        "`fort_target_query_affiliation.Any` was removed in 42.30.",
        "List what to hit: `Targets := array{fort_target_query_affiliation.Hostile, fort_target_query_affiliation.Neutral}`.",
        "error",
    ),
    (
        r"\bTarget\s*:=\s*fort_target_query_affiliation\b",
        "Ability target queries take `Targets` (an array) since 42.30.",
        "Use `Targets := array{fort_target_query_affiliation.Hostile}`.",
        "error",
    ),
    // 42.40 ability renames (verified: Script error 3506 on the old names).
    (r"\bCentralAngle\b", "`fort_wedge_ability_target_query.CentralAngle` was renamed in 42.40.", "Use `Angle`, in radians: `Angle := 1.5708` for 90 degrees.", "error"),
    (r"\bself_ability_target_query\b", "`self_ability_target_query` was renamed in 42.40.", "Use `fort_self_ability_target_query{}`.", "error"),
    (
        r"\bMakeAbilityEffectComponent\b",
        "`MakeAbilityEffectComponent` was removed in 42.40.",
        "Build the effect prefab in `MakeAbility()` and keep your logic in its `ability_effect_component`.",
        "error",
    ),
    // 43.00 makes event(t) subscribable; a hand-written Subscribe extension becomes ambiguous.
    (
        r"^\s*\(\s*\w+\s*:\s*event\b.*?\)\s*\.\s*Subscribe\s*\(",
        "A `Subscribe` extension on `event` breaks in 43.00, when `event(t)` gets a built-in `Subscribe`.",
        "Await the event in a loop instead (skill verse `events_subscriptions`) and delete this extension.",
        "warning",
    ),
];
static BAD_API_RES: LazyLock<Vec<Regex>> = LazyLock::new(|| BAD_API_RULES.iter().map(|(p, ..)| rx(p)).collect());

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The matches of `rx` in `line[from..to]` not right after a word character or one of
/// `not_after` (Python's `(?<![\w...])` before the pattern). `None` = no such check.
fn finds<'a>(rx: &Regex, line: &'a str, from: usize, to: usize, not_after: Option<&str>) -> Vec<Captures<'a>> {
    let hay = &line[..to.min(line.len())];
    let mut out = Vec::new();
    let mut pos = from.min(hay.len());
    while pos <= hay.len() {
        let Some(caps) = rx.captures_at(hay, pos) else { break };
        let whole = caps.get(0).expect("group 0");
        let next = hay[whole.start()..].chars().next().map_or(1, char::len_utf8);
        let after_bad = not_after.is_some_and(|extra| hay[..whole.start()].chars().next_back().is_some_and(|p| is_word(p) || extra.contains(p)));
        if after_bad {
            pos = whole.start() + next;
            continue;
        }
        pos = if whole.end() > whole.start() { whole.end() } else { whole.end() + next };
        out.push(caps);
    }
    out
}

fn all(rx: &Regex, line: &str, not_after: Option<&str>) -> Vec<String> {
    finds(rx, line, 0, line.len(), not_after).iter().map(|c| c.get(1).map_or("", |g| g.as_str()).to_string()).collect()
}

/// `_indent`: leading width with tabs every 4 columns.
fn indent(line: &str) -> usize {
    let mut col = 0;
    for c in line.chars() {
        match c {
            ' ' => col += 1,
            '\t' => col = (col / 4 + 1) * 4,
            _ => break,
        }
    }
    col
}

fn blank(line: &str) -> bool {
    line.trim().is_empty()
}

/// `_strip_comments_and_strings`: blank string contents and comments, keeping columns.
fn strip_comments_and_strings(lines: &[&str]) -> Vec<String> {
    let mut in_block = false;
    lines
        .iter()
        .map(|line| {
            let chars: Vec<char> = line.chars().collect();
            let (n, mut i, mut buf) = (chars.len(), 0, String::new());
            let at = |i: usize, s: &str| s.chars().enumerate().all(|(k, c)| chars.get(i + k) == Some(&c));
            while i < n {
                if in_block {
                    if at(i, "#>") {
                        in_block = false;
                        buf.push_str("  ");
                        i += 2;
                    } else {
                        buf.push(' ');
                        i += 1;
                    }
                    continue;
                }
                if at(i, "<#") {
                    in_block = true;
                    buf.push_str("  ");
                    i += 2;
                    continue;
                }
                let ch = chars[i];
                if ch == '#' {
                    buf.push_str(&" ".repeat(n - i));
                    break;
                }
                if ch == '"' {
                    buf.push('"');
                    i += 1;
                    while i < n {
                        let c = chars[i];
                        if c == '\\' && i + 1 < n {
                            buf.push_str("  ");
                            i += 2;
                            continue;
                        }
                        if c == '"' {
                            buf.push('"');
                            i += 1;
                            break;
                        }
                        buf.push(' ');
                        i += 1;
                    }
                    continue;
                }
                buf.push(ch);
                i += 1;
            }
            buf
        })
        .collect()
}

/// `_match_close`: the byte closing `line[start]`, or the line's length when unbalanced.
fn match_close(line: &str, start: usize, open: u8, close: u8) -> usize {
    let mut depth = 0;
    for (i, &c) in line.as_bytes().iter().enumerate().skip(start) {
        if c == open {
            depth += 1;
        } else if c == close {
            depth -= 1;
            if depth == 0 {
                return i;
            }
        }
    }
    line.len()
}

fn top_level_commas(line: &str) -> usize {
    let (mut depth, mut count) = (0i32, 0);
    for c in line.chars() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth <= 0 => count += 1,
            _ => {}
        }
    }
    count
}

/// `_body_range`: the lines after `start` indented deeper than `ind` (blank lines inside).
fn body_range(code: &[String], start: usize, ind: usize) -> Range<usize> {
    let (mut j, mut end) = (start + 1, start + 1);
    while j < code.len() {
        if blank(&code[j]) {
            j += 1;
            continue;
        }
        if indent(&code[j]) <= ind {
            break;
        }
        j += 1;
        end = j;
    }
    start + 1..end
}

/// `module_names_for_path`: the folders under the `Content/Verse` holding `path` (each is a
/// Verse module); none outside one or when it can't be listed.
#[allow(clippy::disallowed_methods)] // only ever called inside spawn_blocking
pub fn module_names_for_path(path: &str) -> BTreeSet<String> {
    let norm = path.replace('\\', "/");
    let marker = "/Content/Verse/";
    let Some(idx) = norm.find(marker) else { return BTreeSet::new() };
    let root = &norm[..idx + marker.len() - 1];
    let Ok(entries) = std::fs::read_dir(root) else { return BTreeSet::new() };
    entries
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| !name.starts_with('.'))
        .collect()
}

struct Func {
    name: String,
    line: usize,
    indent: usize,
    effects: BTreeSet<String>,
}

struct Ctx {
    code: Vec<String>,
    module_names: BTreeSet<String>,
    funcs: Vec<Func>,
    sig_lines: HashSet<usize>,
    top_level_lines: BTreeSet<usize>,
    field_lines: Vec<usize>,
    usings: Vec<String>,
}

impl Ctx {
    fn new(source: &str, module_names: BTreeSet<String>) -> Ctx {
        let raw = splitlines(source);
        let mut ctx = Ctx {
            code: strip_comments_and_strings(&raw),
            module_names,
            funcs: Vec::new(),
            sig_lines: HashSet::new(),
            top_level_lines: BTreeSet::new(),
            field_lines: Vec::new(),
            usings: Vec::new(),
        };
        ctx.scan_structure();
        ctx
    }

    fn scan_structure(&mut self) {
        let mut func_stack: Vec<usize> = Vec::new();
        let mut class_stack: Vec<(usize, Option<usize>)> = Vec::new();
        for (i, line) in self.code.iter().enumerate() {
            if blank(line) {
                continue;
            }
            if let Some(m) = USING_RE.captures(line) {
                self.usings.push(m[1].to_string());
                continue;
            }
            let ind = indent(line);
            while func_stack.last().is_some_and(|&top| ind <= top) {
                func_stack.pop();
            }
            while class_stack.last().is_some_and(|&(top, _)| ind <= top) {
                class_stack.pop();
            }
            let in_func = !func_stack.is_empty();
            if !in_func {
                self.top_level_lines.insert(i);
            }
            if let Some(last) = class_stack.last_mut().filter(|c| c.1.is_none()) {
                last.1 = Some(ind);
            }
            if let Some(m) = SIG_RE.captures(line).filter(|m| !KEYWORDS.contains(&&m[2])) {
                let effects = EFFECT_RE.captures_iter(&m[5]).map(|e| e[1].to_string()).filter(|e| EFFECT_SPECIFIERS.contains(&e.as_str())).collect();
                self.funcs.push(Func { name: m[2].to_string(), line: i, indent: ind, effects });
                self.sig_lines.insert(i);
                func_stack.push(ind);
                continue;
            }
            if CLASS_RE.is_match(line) {
                class_stack.push((ind, None));
                continue;
            }
            if !in_func && class_stack.last().is_some_and(|c| c.1 == Some(ind)) {
                self.field_lines.push(i);
            }
        }
    }

    fn has_using(&self, needle: &str) -> bool {
        self.usings.iter().any(|u| u.contains(needle))
    }

    fn declared_as(&self, name: &str, type_name: &str) -> bool {
        let pat = rx(&format!(r"\b{}\s*:\s*{}\b", regex::escape(name), regex::escape(type_name)));
        self.code.iter().any(|line| pat.is_match(line))
    }
}

fn finding(line_idx: usize, rule: &str, severity: &str, message: String, fix: String) -> Value {
    json!({"line": line_idx + 1, "rule": rule, "severity": severity, "message": message, "fix": fix})
}

/// `(?<![\w.])(?:Self\.)?(names)\(`'s pattern, without the lookbehind.
fn call_re(names: &BTreeSet<&str>) -> Regex {
    rx(&format!(r"(?:Self\.)?({})\(", names.iter().map(|n| regex::escape(n)).collect::<Vec<_>>().join("|")))
}

fn rule_no_rollback_in_failure_context(ctx: &Ctx) -> Vec<Value> {
    let names: BTreeSet<&str> = ctx.funcs.iter().filter(|f| f.effects.is_empty()).map(|f| f.name.as_str()).collect();
    if names.is_empty() {
        return Vec::new();
    }
    let call = call_re(&names);
    let (mut seen, mut out) = (HashSet::new(), Vec::new());
    let mut report = |line_idx: usize, name: &str| {
        if !seen.insert((line_idx, name.to_string())) {
            return;
        }
        out.push(finding(
            line_idx,
            "no_rollback_in_failure_context",
            "error",
            format!("`{name}` has no effect specifier (default no_rollback) so it cannot be called in a failure context; declare it `<transacts>` or bind the result to a local before the `if`."),
            format!("Add `<transacts>` after the parameter list of `{name}`, or `Result := {name}(...)` on the line before the `if`/`[]`."),
        ));
    };
    let code = &ctx.code;
    for (i, line) in code.iter().enumerate() {
        if ctx.sig_lines.contains(&i) {
            continue;
        }
        let mut spans: Vec<(usize, usize)> = IF_PAREN_RE.find_iter(line).map(|m| (m.end() - 1, match_close(line, m.end() - 1, b'(', b')'))).collect();
        spans.extend(line.match_indices('[').map(|(at, _)| (at, match_close(line, at, b'[', b']'))));
        for (start, end) in spans {
            for caps in finds(&call, line, start, end, Some(".")) {
                report(i, &caps[1]);
            }
        }
        if IF_HEAD_RE.is_match(line) {
            for j in body_range(code, i, indent(line)) {
                if blank(&code[j]) {
                    continue;
                }
                if THEN_ELSE_RE.is_match(&code[j]) {
                    break;
                }
                for name in all(&call, &code[j], Some(".")) {
                    report(j, &name);
                }
            }
        }
    }
    out
}

fn rule_reserved_underscore(ctx: &Ctx) -> Vec<Value> {
    let hit = |line: &str| UNDERSCORE_RES.iter().any(|(r, not_after)| !finds(r, line, 0, line.len(), (!not_after.is_empty()).then_some(*not_after)).is_empty());
    (ctx.code.iter().enumerate())
        .filter(|(_, line)| hit(line))
        .map(|(i, _)| {
            finding(
                i,
                "reserved_underscore_binding",
                "error",
                "`_` is reserved in Verse and cannot be used as a binding name.".into(),
                "Name the binding (e.g. `Unused`, `Index`) even if it is not read.".into(),
            )
        })
        .collect()
}

fn rule_multiline_signature(ctx: &Ctx) -> Vec<Value> {
    let mut out = Vec::new();
    for &i in &ctx.top_level_lines {
        let line = &ctx.code[i];
        let Some(m) = SIG_START_RE.captures(line).filter(|m| !KEYWORDS.contains(&&m[1])) else { continue };
        if line.matches('(').count() > line.matches(')').count() {
            out.push(finding(
                i,
                "multiline_signature",
                "error",
                format!("`{}(` opens a parameter list that is not closed on this line; multi-line signatures leave a dangling `=` (Script error 3104).", &m[1]),
                "Keep the whole signature — name, parameters, effects, `:type =` — on one line.".into(),
            ));
        }
    }
    out
}

fn rule_shadowed_builtin(ctx: &Ctx) -> Vec<Value> {
    let mut out = Vec::new();
    for (i, line) in ctx.code.iter().enumerate() {
        for name in all(&SHADOW_RE, line, Some(".@?")) {
            out.push(finding(
                i,
                "shadowed_builtin",
                "warning",
                format!("`{name}` shadows a built-in function; later calls become ambiguous (Script error 3588/3532)."),
                format!("Rename the binding (e.g. `{name}Value`, `My{name}`)."),
            ));
        }
    }
    out
}

fn rule_field_initialiser_call(ctx: &Ctx) -> Vec<Value> {
    (ctx.field_lines.iter())
        .filter_map(|&i| FIELD_CALL_RE.captures(&ctx.code[i]).map(|m| (i, m[1].to_string())))
        .map(|(i, call)| {
            finding(
                i,
                "field_initialiser_call",
                "error",
                format!("Field initialiser calls `{call}(`; field initialisers must be literals or archetypes (Script error 3582)."),
                "Give the field a literal/archetype default and assign the computed value in OnBegin.".into(),
            )
        })
        .collect()
}

fn rule_missing_using(ctx: &Ctx) -> Vec<Value> {
    let (mut out, mut reported) = (Vec::new(), HashSet::new());
    for (rx, needle, path) in USING_RES.iter() {
        if ctx.has_using(needle) {
            continue;
        }
        let Some((i, m)) = ctx.code.iter().enumerate().find_map(|(i, line)| rx.find(line).map(|m| (i, m.as_str()))) else { continue };
        if !reported.insert(*path) {
            continue;
        }
        let token = m.trim_end_matches(['{', '(', ' ']).trim();
        out.push(finding(i, "missing_using", "error", format!("`{token}` is used but there is no `using {{ {path} }}`."), format!("Add `using {{ {path} }}` at the top of the file.")));
    }
    out
}

fn rule_array_block_tuples(ctx: &Ctx) -> Vec<Value> {
    let (code, mut out) = (&ctx.code, Vec::new());
    for (i, line) in code.iter().enumerate() {
        if !ARRAY_BLOCK_RE.is_match(line) {
            continue;
        }
        let body: Vec<usize> = body_range(code, i, indent(line)).filter(|&j| !blank(&code[j])).collect();
        let Some(&first) = body.first() else { continue };
        let level = indent(&code[first]);
        let tuple = body.iter().any(|&j| indent(&code[j]) == level && !ARCHETYPE_HEADER_RE.is_match(&code[j]) && top_level_commas(&code[j]) > 0);
        if tuple {
            out.push(finding(
                i,
                "array_block_commas",
                "error",
                "`array:` block lines contain top-level commas — each line becomes a tuple, not an element.".into(),
                "Use `array{a, b, c}` (or one element per line without commas).".into(),
            ));
        }
    }
    out
}

fn rule_c_style_comment(ctx: &Ctx) -> Vec<Value> {
    (ctx.code.iter().enumerate())
        .filter(|(_, line)| C_COMMENT_RE.is_match(line))
        .map(|(i, _)| finding(i, "c_style_comment", "error", "C-style `//` or `/*` is not a Verse comment.".into(), "Use `#` for line comments and `<# ... #>` for block comments.".into()))
        .collect()
}

fn rule_decides_set_without_transacts(ctx: &Ctx) -> Vec<Value> {
    let mut out = Vec::new();
    for f in ctx.funcs.iter().filter(|f| f.effects.contains("decides") && !f.effects.contains("transacts")) {
        if let Some(j) = body_range(&ctx.code, f.line, f.indent).find(|&j| SET_RE.is_match(&ctx.code[j])) {
            out.push(finding(
                j,
                "decides_set_without_transacts",
                "error",
                format!("`{}` is `<decides>` without `<transacts>` but its body uses `set`.", f.name),
                format!("Declare `{}` as `<decides><transacts>`.", f.name),
            ));
        }
    }
    out
}

fn rule_known_bad_api(ctx: &Ctx) -> Vec<Value> {
    let mut out = Vec::new();
    for (i, line) in ctx.code.iter().enumerate() {
        for (rx, (_, msg, fix, sev)) in BAD_API_RES.iter().zip(BAD_API_RULES.iter()) {
            if rx.is_match(line) {
                out.push(finding(i, "unknown_api", sev, msg.to_string(), fix.to_string()));
            }
        }
        for m in TOSTRING_RE.captures_iter(line) {
            if ctx.declared_as(&m[1], "logic") {
                out.push(finding(
                    i,
                    "unknown_api",
                    "error",
                    format!("`ToString({})` — ToString has no `logic` overload.", &m[1]),
                    format!("Use `if ({}?) then \"true\" else \"false\"`.", &m[1]),
                ));
            }
        }
    }
    out
}

fn rule_decides_called_with_parens(ctx: &Ctx) -> Vec<Value> {
    let names: BTreeSet<&str> = ctx.funcs.iter().filter(|f| f.effects.contains("decides")).map(|f| f.name.as_str()).collect();
    if names.is_empty() {
        return Vec::new();
    }
    let call = call_re(&names);
    let mut out = Vec::new();
    for (i, line) in ctx.code.iter().enumerate() {
        if ctx.sig_lines.contains(&i) {
            continue;
        }
        for name in all(&call, line, Some(".")) {
            out.push(finding(
                i,
                "decides_called_with_parens",
                "error",
                format!("`{name}` is `<decides>` and must be called with `[]`, not `()`."),
                format!("Write `{name}[...]` inside a failure context (`if`, `for`, `[]`)."),
            ));
        }
    }
    out
}

fn rule_int_division(ctx: &Ctx) -> Vec<Value> {
    let mut out = Vec::new();
    for (i, line) in ctx.code.iter().enumerate() {
        if line.contains("Floor[") || line.contains("Int[") {
            continue;
        }
        let Some(m) = INT_DIV_RE.captures(line) else { continue };
        let int = |op: &str| op.chars().all(char::is_numeric) || ctx.declared_as(op, "int");
        if int(&m[1]) && int(&m[2]) {
            out.push(finding(
                i,
                "int_division",
                "warning",
                "`/` on two ints yields `rational` and needs a failure context (Script error 3512/3509).".into(),
                "Use `Floor[A / B]` inside an `if`, or convert to float first (`A * 1.0 / B`).".into(),
            ));
        }
    }
    out
}

fn rule_lone_braces_after_if(ctx: &Ctx) -> Vec<Value> {
    let (code, mut out) = (&ctx.code, Vec::new());
    for (i, line) in code.iter().enumerate() {
        if !IF_ELSE_HEAD_RE.is_match(line) {
            continue;
        }
        let Some(j) = (i + 1..code.len()).find(|&j| !blank(&code[j])) else { continue };
        if indent(&code[j]) > indent(line) && LONE_BRACES_RE.is_match(&code[j]) {
            out.push(finding(
                j,
                "lone_braces_block",
                "error",
                "A line that is only `{}` under `if (...):`/`else:` is a parse error (Script error 3100: Expected expression, got { in indented block).".into(),
                "Put `{}` on the same line as the head: `if (set M[K] = V) {}`.".into(),
            ));
        }
    }
    out
}

fn rule_module_name_shadow(ctx: &Ctx) -> Vec<Value> {
    let names: Vec<String> = ctx.module_names.iter().filter(|n| IDENT_RE.is_match(n)).map(|n| regex::escape(n)).collect();
    if names.is_empty() {
        return Vec::new();
    }
    let shadow = rx(&format!(r"(?:var\s+)?({})\s*:", names.join("|")));
    let mut out = Vec::new();
    for (i, line) in ctx.code.iter().enumerate() {
        if MODULE_DECL_RE.is_match(line) {
            continue;
        }
        for name in all(&shadow, line, Some(".@?")) {
            out.push(finding(
                i,
                "module_name_shadow",
                "warning",
                format!("`{name}` is also a Verse module folder under Content/Verse; the binding is ambiguous with the module (Script error 3532)."),
                format!("Rename the binding (e.g. `{name}Ref`, `My{name}`)."),
            ));
        }
    }
    out
}

fn rule_missing_fortnite_ui_using(ctx: &Ctx) -> Vec<Value> {
    if ctx.has_using(FORTNITE_UI_USING) {
        return Vec::new();
    }
    let hit = ctx.code.iter().enumerate().find_map(|(i, line)| UI_TOKEN_RE.captures(line).map(|m| (i, m[1].to_string())));
    hit.map(|(i, token)| {
        finding(
            i,
            "missing_fortnite_ui_using",
            "error",
            format!("`{token}` needs `using {{ {FORTNITE_UI_USING} }}` (`/UnrealEngine.com/Temporary/UI` alone is not enough)."),
            format!("Add `using {{ {FORTNITE_UI_USING} }}` at the top of the file."),
        )
    })
    .into_iter()
    .collect()
}

/// v42.10 validator: every class placed in a concrete_subtype field must be `<concrete>`.
fn rule_concrete_subtype_editable(ctx: &Ctx) -> Vec<Value> {
    let mut out = Vec::new();
    for (i, line) in ctx.code.iter().enumerate() {
        let Some(m) = CONCRETE_SUBTYPE_RE.captures(line) else { continue };
        let prev = if i > 0 { ctx.code[i - 1].as_str() } else { "" };
        if !line.contains("@editable") && !prev.contains("@editable") {
            continue;
        }
        out.push(finding(
            i,
            "concrete_subtype_editable",
            "warning",
            format!("`concrete_subtype({})` @editable: from v42.10 the editor validates that every class assigned to this field is itself `<concrete>` (all fields defaulted); a non-concrete class fails validation on republish.", &m[1]),
            "Declare your own candidate classes `class<concrete>` (stock /Fortnite.com/Weapons and /Fortnite.com/Items classes already are), or drop the field.".into(),
        ));
    }
    out
}

const RULES: [fn(&Ctx) -> Vec<Value>; 16] = [
    rule_no_rollback_in_failure_context,
    rule_reserved_underscore,
    rule_multiline_signature,
    rule_shadowed_builtin,
    rule_field_initialiser_call,
    rule_missing_using,
    rule_array_block_tuples,
    rule_c_style_comment,
    rule_decides_set_without_transacts,
    rule_known_bad_api,
    rule_decides_called_with_parens,
    rule_int_division,
    rule_lone_braces_after_if,
    rule_module_name_shadow,
    rule_missing_fortnite_ui_using,
    rule_concrete_subtype_editable,
];

/// `lint_verse`: the findings for one Verse source, by line then rule. `module_names`
/// None = read from disk when `path` is inside a `Content/Verse` tree.
pub fn lint_verse(source: &str, path: &str, module_names: Option<BTreeSet<String>>) -> Vec<Value> {
    if path.to_lowercase().ends_with(".digest.verse") {
        return Vec::new();
    }
    let names = module_names.unwrap_or_else(|| if path.is_empty() { BTreeSet::new() } else { module_names_for_path(path) });
    let ctx = Ctx::new(source, names);
    let mut findings: Vec<Value> = RULES.iter().flat_map(|rule| rule(&ctx)).collect();
    findings.sort_by(|a, b| (a["line"].as_u64(), a["rule"].as_str()).cmp(&(b["line"].as_u64(), b["rule"].as_str())));
    findings
}

/// `summarize_findings`.
pub fn summarize_findings(findings: &[Value]) -> Value {
    let errors = findings.iter().filter(|f| f["severity"] == "error").count();
    json!({"errors": errors, "warnings": findings.len() - errors, "findings": findings})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(source: &str) -> Vec<(u64, String)> {
        lint_verse(source, "", Some(BTreeSet::from(["Game".to_string()]))).iter().map(|f| (f["line"].as_u64().unwrap(), f["rule"].as_str().unwrap().to_string())).collect()
    }

    #[test]
    fn each_rule_fires_on_its_mistake() {
        let source = "\
using { /Fortnite.com/Devices }
my_device := class(creative_device):
    Count : int = MakeCount()
    Check(X:int)<decides>:void =
        set Total = 1
    Helper(X:int):int = X
    OnBegin<override>()<suspends>:void =
        if (Helper(1) > 0, Check(2)):
            Print(\"hi // not a comment\")
        for (_ : Items) {}
        Distance := 3.0
        Game : int = 1
        // old comment
        MyTimer.Reset()
        A : int = 4
        B := A / 2
        if (Y > 0):
            {}
        L := text_block{}
        Ok := vector3{}
";
        let got = rules(source);
        for want in [
            (3, "field_initialiser_call"),
            (5, "decides_set_without_transacts"),
            (8, "no_rollback_in_failure_context"),
            (8, "decides_called_with_parens"),
            (10, "reserved_underscore_binding"),
            (11, "shadowed_builtin"),
            (12, "module_name_shadow"),
            (13, "c_style_comment"),
            (14, "unknown_api"),
            (16, "int_division"),
            (18, "lone_braces_block"),
            (19, "missing_fortnite_ui_using"),
            (20, "missing_using"),
        ] {
            assert!(got.contains(&(want.0, want.1.to_string())), "{want:?} not in {got:?}");
        }
        assert!(!got.iter().any(|(line, _)| *line == 9), "a string's text is blanked");
    }

    #[test]
    fn a_lookbehind_skips_a_member_call_but_finds_the_next_one() {
        let call = call_re(&BTreeSet::from(["Foo"]));
        assert_eq!(all(&call, "x.Foo(1) + Foo(2) + Self.Foo(3) + aFoo(4)", Some(".")), ["Foo", "Foo"]); // Foo(2), Self.Foo(3): Python's lookbehind finds these two
        assert_eq!(all(&SHADOW_RE, "var Distance : float = 1.0", Some(".@?")), ["Distance"]);
        assert!(all(&SHADOW_RE, "X.Distance:", Some(".@?")).is_empty());
    }

    #[test]
    fn clean_and_digest_sources_have_no_findings() {
        assert!(rules("using { /Fortnite.com/Devices }\nmy_device := class(creative_device):\n    OnBegin<override>()<suspends>:void = {}\n").is_empty());
        assert!(lint_verse("x // y", "a.digest.verse", None).is_empty());
        assert_eq!(summarize_findings(&lint_verse("a // b", "", None)), json!({"errors": 1, "warnings": 0, "findings": lint_verse("a // b", "", None)}));
        assert_eq!(indent("\t  x"), 6);
    }
}
