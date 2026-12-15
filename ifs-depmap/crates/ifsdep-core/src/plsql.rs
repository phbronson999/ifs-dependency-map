//! Lightweight scanner for `.plsql` and `.plsvc` files.
//!
//! Finds top-level PROCEDURE/FUNCTION declarations (with layer annotations),
//! and `Xxx_API.Method` calls together with any `@DynamicComponentDependency`
//! or `$IF Component_X_SYS.INSTALLED $THEN` guard around them. Comments and
//! string literals are blanked out first so they can't produce false calls.

use std::collections::HashSet;

#[derive(Debug, Clone)]
pub struct Method {
    pub kind: &'static str,
    pub name: String,
    pub line: usize,
    pub modifier: Option<String>,
    pub dynamic: Option<String>,
    /// Every `@DynamicComponentDependency` above the method; `dynamic` is the last one.
    pub dynamic_all: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Call {
    /// Upper-cased package name, e.g. `INVENTORY_PART_API`.
    pub package: String,
    pub method: String,
    pub line: usize,
    pub in_method: Option<usize>,
    /// Component of the nearest enclosing `$IF Component_X_SYS.INSTALLED` guard.
    pub guard: Option<String>,
    /// Every component the enclosing `$IF`s guarantee, nearest first: all of an AND
    /// (`$IF Component_A_SYS.INSTALLED AND Component_B_SYS.INSTALLED`), and the outer `$IF`s too.
    pub guards: Vec<String>,
}

/// A table or view read or written in SQL (`FROM x`, `JOIN x`, `UPDATE x`, `INSERT INTO x`).
#[derive(Debug, Clone)]
pub struct Read {
    pub relation: String,
    pub line: usize,
    pub in_method: Option<usize>,
}

#[derive(Debug, Default)]
pub struct ParsedPlsql {
    pub component: Option<String>,
    pub layer: Option<String>,
    pub methods: Vec<Method>,
    pub calls: Vec<Call>,
    pub reads: Vec<Read>,
    /// Package-level declarations (types, constants, variables, cursors, exceptions) by name:
    /// what `Xxx_API.Name` can refer to besides a method.
    pub decls: Vec<(String, usize)>,
}

pub(crate) fn is_ident(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '$' || c == '#'
}

/// Reads an identifier starting at byte `i`; returns (ident, end).
fn ident_at(line: &str, i: usize) -> (&str, usize) {
    let end = line[i..].find(|c: char| !is_ident(c)).map(|e| i + e).unwrap_or(line.len());
    (&line[i..end], end)
}

fn skip_ws(line: &str, i: usize) -> usize {
    line[i..].find(|c: char| !c.is_whitespace()).map(|e| i + e).unwrap_or(line.len())
}

/// `PROCEDURE Name` / `FUNCTION Name` starting in column 0.
fn decl_at_col0(line: &str) -> Option<(&'static str, &str)> {
    let first = line.split(|c: char| c.is_whitespace()).next()?;
    let kind = if first.eq_ignore_ascii_case("procedure") {
        "procedure"
    } else if first.eq_ignore_ascii_case("function") {
        "function"
    } else {
        return None;
    };
    let start = skip_ws(line, first.len());
    if start == first.len() {
        return None; // needs whitespace before the name
    }
    let (name, _) = ident_at(line, start);
    if name.is_empty() || !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        return None;
    }
    Some((kind, name))
}

/// A declaration on a (trimmed) line outside any method: `TYPE Name IS`, `SUBTYPE Name IS`,
/// `CURSOR Name`, or `name CONSTANT ...` / `name EXCEPTION;` / `name Some_Type;`.
fn package_decl(line: &str) -> Option<&str> {
    if !line.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    let (first, end) = ident_at(line, 0);
    let start = skip_ws(line, end);
    if start == end {
        return None;
    }
    let (second, _) = ident_at(line, start);
    if second.is_empty() || !second.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    let up = first.to_ascii_uppercase();
    if matches!(up.as_str(), "TYPE" | "SUBTYPE" | "CURSOR") {
        return Some(second);
    }
    const NOT_A_NAME: &[&str] = &[
        "BEGIN", "END", "IS", "AS", "EXCEPTION", "WHEN", "IF", "ELSE", "ELSIF", "LOOP", "FOR", "WHILE",
        "RETURN", "PROCEDURE", "FUNCTION", "PRAGMA", "DECLARE", "LAYER", "COMPONENT", "CREATE", "PACKAGE",
        "NULL", "OPEN", "CLOSE", "FETCH", "INSERT", "UPDATE", "DELETE", "SELECT", "MERGE", "COMMIT",
        "ROLLBACK", "RAISE", "EXIT", "GOTO", "CASE", "WITH", "VALUES", "INTO", "FROM", "WHERE", "AND", "OR",
        "EXECUTE", "SAVEPOINT", "LOCK", "SET", "GRANT", "ALTER", "DROP", "UNION", "ORDER", "GROUP", "HAVING",
        "CONTINUE", "FORALL", "BULK", "USING", "THEN", "NOT", "PIPE", "OUT", "IN",
    ];
    (!NOT_A_NAME.contains(&up.as_str())).then_some(first)
}

/// Every `Xxx_API.Method` and `Xxx_SYS.Method` in the line → (PACKAGE upper-cased, Method).
pub fn calls_in(line: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < line.len() {
        let c = line[i..].chars().next().unwrap();
        if !c.is_ascii_alphabetic() || (i > 0 && line[..i].chars().next_back().is_some_and(is_ident)) {
            i += c.len_utf8();
            continue;
        }
        let (word, end) = ident_at(line, i);
        i = end.max(i + 1);
        // `Xxx_API.Method` and `Xxx_SYS.Method` (packages renamed by DB_PACKAGE_NAME), but not
        // `Component_X_SYS.INSTALLED`: a generated flag, not a package in any source file.
        let suffix = if word.len() > 4 { word[word.len() - 4..].to_ascii_lowercase() } else { String::new() };
        let component_flag = suffix == "_sys" && word.len() > 10 && word[..10].eq_ignore_ascii_case("component_");
        if !matches!(suffix.as_str(), "_api" | "_sys") || component_flag {
            continue;
        }
        let dot = skip_ws(line, end);
        if !line[dot..].starts_with('.') {
            continue;
        }
        let m = skip_ws(line, dot + 1);
        let (method, mend) = ident_at(line, m);
        if !method.is_empty() && method.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
            out.push((word.to_ascii_uppercase(), method.to_string()));
            i = mend;
        }
    }
    out
}

/// Unqualified calls within the same package: `Check_Insert___(rec_);` or `Do_It;`.
/// Anything followed by `(` or `;` that isn't part of `Pkg.Method` is a candidate;
/// the builder keeps only names that are methods of the same package.
fn local_calls_in(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < line.len() {
        let c = line[i..].chars().next().unwrap();
        if !(c.is_ascii_alphabetic()) || (i > 0 && line[..i].chars().next_back().is_some_and(|p| is_ident(p) || p == '.')) {
            i += c.len_utf8();
            continue;
        }
        let (word, end) = ident_at(line, i);
        i = end.max(i + 1);
        let next = line[end..].trim_start();
        // Variables end in a single `_` (`rec_`); private methods end in `__` / `___`.
        let variable = word.ends_with('_') && !word.ends_with("__");
        if word.contains('_') && !variable && (next.starts_with('(') || next.starts_with(';')) {
            let before = line[..end - word.len()].trim_end().to_ascii_uppercase();
            // `OPEN c;`, `CLOSE c;` and `FETCH c` name a cursor, never a method.
            let after_keyword = |k: &str| {
                before.strip_suffix(k).is_some_and(|b| !b.chars().next_back().is_some_and(is_ident))
            };
            if !before.ends_with("END") && !["OPEN", "CLOSE", "FETCH"].into_iter().any(after_keyword) {
                out.push(word.to_string());
            }
        }
    }
    out
}

/// The word in front of the first `name` standing on its own in `line`, upper-cased.
fn word_before(line: &str, name: &str) -> String {
    let upper = line.to_ascii_uppercase();
    let target = name.to_ascii_uppercase();
    let mut from = 0;
    while let Some(p) = upper[from..].find(&target) {
        let at = from + p;
        let end = at + target.len();
        let alone = !upper[..at].chars().next_back().is_some_and(is_ident) && !upper[end..].chars().next().is_some_and(is_ident);
        if alone {
            let before = upper[..at].trim_end();
            let start = before.rfind(|c: char| !is_ident(c)).map_or(0, |i| i + before[i..].chars().next().map_or(1, char::len_utf8));
            return before[start..].to_string();
        }
        from = end;
    }
    String::new()
}

/// `Component_Proj_SYS.INSTALLED` → `PROJ`.
fn guard_component(line: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let mut from = 0;
    while let Some(p) = lower[from..].find("component_") {
        let start = from + p + "component_".len();
        let (word, end) = ident_at(&lower, start);
        from = start;
        let Some(comp) = word.strip_suffix("_sys") else { continue };
        let dot = skip_ws(&lower, end);
        if lower[dot..].starts_with('.') && lower[skip_ws(&lower, dot + 1)..].starts_with("installed") {
            return Some(comp.to_ascii_uppercase());
        }
    }
    None
}

/// Every component a `$IF` / `$ELSIF` condition guarantees. All of them when the condition only
/// ANDs `Component_X_SYS.INSTALLED` checks (issue #23); with an OR or NOT in it, the first one,
/// as `guard_component` reads it (issue #25).
fn guard_components(cond: &str) -> Vec<String> {
    let lower = cond.to_ascii_lowercase();
    if lower.split(|c: char| !is_ident(c)).any(|w| w == "or" || w == "not") {
        return guard_component(cond).into_iter().collect();
    }
    let mut out: Vec<String> = Vec::new();
    let mut from = 0;
    while let Some(p) = lower[from..].find("component_") {
        let start = from + p + "component_".len();
        let (word, end) = ident_at(&lower, start);
        from = start;
        let Some(comp) = word.strip_suffix("_sys") else { continue };
        let dot = skip_ws(&lower, end);
        if lower[dot..].starts_with('.') && lower[skip_ws(&lower, dot + 1)..].starts_with("installed") {
            let comp = comp.to_ascii_uppercase();
            if !out.contains(&comp) {
                out.push(comp);
            }
        }
    }
    out
}

/// The components every open `$IF` guarantees, nearest first.
fn in_guards(sets: &[Vec<String>]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for c in sets.iter().rev().flatten() {
        if !out.contains(c) {
            out.push(c.clone());
        }
    }
    out
}

pub fn parse(text: &str) -> ParsedPlsql {
    let mut out = ParsedPlsql::default();

    // Header: `layer Cust;` / `component X;` lines. Not the `--  Component:  SHPORD` comment: it's
    // copied between files and goes stale (25R1: 25 of 9,807 disagree with their folder, and
    // every one with an .entity has the folder's component there), so the folder decides.
    for line in text.lines().take(80) {
        let t = line.trim();
        if !t.starts_with("--") {
            // Only `layer Cust;` / `component SHPORD;`: a record field or parameter can also
            // start a line with these words (`component VARCHAR2(30),`).
            let lower = t.to_ascii_lowercase();
            let statement = |v: &str| -> Option<String> {
                let name = v.strip_suffix(';')?.trim();
                (!name.is_empty() && name.chars().all(is_ident)).then(|| name.to_string())
            };
            if let Some(v) = lower.strip_prefix("layer ").and_then(statement) {
                out.layer = Some(capitalize(&v));
            } else if let Some(v) = lower.strip_prefix("component ").and_then(statement) {
                out.component = Some(v.to_ascii_uppercase());
            }
        }
    }

    let cleaned = blank_comments_and_strings(text);
    let mut pending_modifier: Option<String> = None;
    let mut pending_dynamic: Option<String> = None;
    let mut pending_dynamic_all: Vec<String> = Vec::new();
    let mut guards: Vec<Option<String>> = Vec::new();
    // What each open `$IF` guarantees in its current branch, and a condition read so far that
    // hasn't reached its `$THEN` (it can run over several lines).
    let mut guard_sets: Vec<Vec<String>> = Vec::new();
    let mut open_cond: Option<String> = None;
    let mut current: Option<usize> = None;
    let mut in_body = false;
    // Cursors in scope, upper-cased: the package's own and the current method's. A cursor
    // named like a method of the package (`CURSOR release_order` beside `Release_Order`)
    // isn't a call to it. In the method that declares it the cursor hides the method, so the
    // name is never a call there. A package-level cursor can share its name with a procedure,
    // so there only its uses as a cursor (`FOR r IN c(x)`, `CURRENT OF c`) are skipped.
    let mut package_cursors: HashSet<String> = HashSet::new();
    let mut method_cursors: HashSet<String> = HashSet::new();

    for (i, line) in cleaned.lines().enumerate() {
        let line_no = i + 1;
        let t = line.trim();
        if let Some(a) = t.strip_prefix('@') {
            let mut parts = a.split_whitespace();
            match parts.next().unwrap_or("") {
                "Override" | "Overtake" => pending_modifier = Some(a.split_whitespace().next().unwrap().to_string()),
                "DynamicComponentDependency" => {
                    pending_dynamic = parts.next().map(|s| s.trim_end_matches(';').to_ascii_uppercase());
                    pending_dynamic_all.extend(pending_dynamic.clone());
                }
                _ => {}
            }
            continue;
        }
        let tl = t.to_ascii_lowercase();
        if tl.starts_with("$if") {
            guards.push(guard_component(t));
            guard_sets.push(Vec::new());
        } else if tl.starts_with("$else") || tl.starts_with("$elsif") {
            if let Some(top) = guards.last_mut() {
                *top = None;
            }
            if let Some(top) = guard_sets.last_mut() {
                top.clear();
            }
        }
        if tl.starts_with("$if") || tl.starts_with("$elsif") {
            open_cond = Some(String::new());
        }
        if let Some(cond) = open_cond.as_mut() {
            cond.push(' ');
            cond.push_str(t);
            if tl.contains("$then") {
                if let Some(top) = guard_sets.last_mut() {
                    *top = guard_components(cond);
                }
                open_cond = None;
            }
        }
        if let Some((kind, name)) = decl_at_col0(line) {
            out.methods.push(Method {
                kind,
                name: name.to_string(),
                line: line_no,
                modifier: pending_modifier.take(),
                dynamic: pending_dynamic.take(),
                dynamic_all: std::mem::take(&mut pending_dynamic_all),
            });
            current = Some(out.methods.len() - 1);
            method_cursors.clear();
            in_body = true;
            continue;
        }
        // A method body ends at `END Name;` in column 0 (not `END IF;` and the like).
        if in_body && line.starts_with(|c: char| c.is_ascii_alphabetic()) {
            let mut words = tl.split(|c: char| !is_ident(c)).filter(|w| !w.is_empty());
            if words.next() == Some("end") && !matches!(words.next(), Some("if" | "loop" | "case")) {
                in_body = false;
            }
        } else if !in_body {
            if let Some(name) = package_decl(t) {
                out.decls.push((name.to_string(), line_no));
            }
        }
        let mut declared = String::new();
        if let Some(rest) = tl.strip_prefix("cursor ") {
            let (name, _) = ident_at(rest.trim_start(), 0);
            declared = name.to_ascii_uppercase();
            if !declared.is_empty() {
                let scope = if current.is_some() { &mut method_cursors } else { &mut package_cursors };
                scope.insert(declared.clone());
            }
        }
        for name in local_calls_in(line) {
            let up = name.to_ascii_uppercase();
            if up == declared
                || method_cursors.contains(&up)
                || package_cursors.contains(&up) && matches!(word_before(line, &name).as_str(), "IN" | "OF")
            {
                continue;
            }
            out.calls.push(Call {
                package: String::new(),
                method: name,
                line: line_no,
                in_method: current,
                guard: guards.iter().rev().find_map(|g| g.clone()),
                guards: in_guards(&guard_sets),
            });
        }
        for (package, method) in calls_in(line) {
            out.calls.push(Call {
                package,
                method,
                line: line_no,
                in_method: current,
                guard: guards.iter().rev().find_map(|g| g.clone()),
                guards: in_guards(&guard_sets),
            });
        }
        if tl.starts_with("$end") {
            guards.pop();
            guard_sets.pop();
        }
    }
    out.reads = relations_in(&cleaned, &out.methods);
    out
}

/// Scans SQL for the object after FROM / JOIN / UPDATE / INSERT INTO / MERGE INTO.
/// IFS variables end in `_` (`newrec_`), so names ending in `_` are skipped, which
/// also filters `EXTRACT(YEAR FROM date_)` and similar.
/// Relations read or written in already-cleaned SQL, upper-cased, with their lines.
pub fn relations(cleaned: &str) -> Vec<(String, usize)> {
    relations_in(cleaned, &[]).into_iter().map(|r| (r.relation, r.line)).collect()
}

/// Words that end a `FROM a x, b y` list.
pub(crate) const FROM_LIST_END: &[&str] = &[
    "WHERE", "GROUP", "ORDER", "HAVING", "CONNECT", "START", "UNION", "MINUS", "INTERSECT", "FETCH", "FOR",
    "INNER", "LEFT", "RIGHT", "FULL", "CROSS", "NATURAL", "ON", "USING", "SET", "VALUES", "RETURNING", "WHEN",
    "THEN", "ELSE", "END", "BEGIN", "LOOP", "INTO", "SELECT", "PIVOT", "UNPIVOT", "WITH",
];

/// Names a `WITH` clause defines (`WITH a AS (...), b (x, y) AS (...)`), keyed by statement
/// number (statements counted by `;`). They are local to the query, not tables or views.
pub(crate) fn with_names(cleaned: &str) -> HashSet<(usize, String)> {
    let mut toks: Vec<&str> = Vec::new();
    for line in cleaned.lines() {
        let mut j = 0;
        while j < line.len() {
            let c = line[j..].chars().next().unwrap();
            if is_ident(c) {
                let (_, end) = ident_at(line, j);
                toks.push(&line[j..end]);
                j = end;
            } else {
                if !c.is_whitespace() {
                    toks.push(&line[j..j + c.len_utf8()]);
                }
                j += c.len_utf8();
            }
        }
    }
    // `name AS (` or `name (cols) AS (` at toks[i]?
    let defines = |i: usize| -> bool {
        let mut k = i + 1;
        if toks.get(k) == Some(&"(") {
            let mut d = 0;
            while let Some(&t) = toks.get(k) {
                d += (t == "(") as i32 - (t == ")") as i32;
                k += 1;
                if d == 0 {
                    break;
                }
            }
        }
        toks.get(k).is_some_and(|t| t.eq_ignore_ascii_case("AS")) && toks.get(k + 1) == Some(&"(")
    };
    let mut out = HashSet::new();
    let (mut stmt, mut depth) = (0usize, 0i32);
    let mut lists: Vec<i32> = Vec::new(); // depths of open WITH lists
    let mut candidate = false;
    for i in 0..toks.len() {
        let t = toks[i];
        let was_candidate = std::mem::take(&mut candidate);
        match t {
            "(" => depth += 1,
            ")" => {
                depth -= 1;
                lists.retain(|&d| d <= depth);
            }
            ";" => {
                stmt += 1;
                depth = 0;
                lists.clear();
            }
            "," => candidate = lists.last() == Some(&depth),
            _ if t.eq_ignore_ascii_case("WITH") => candidate = true,
            _ if t.eq_ignore_ascii_case("SELECT") && lists.last() == Some(&depth) => {
                lists.pop();
            }
            _ if was_candidate && t.starts_with(|c: char| c.is_ascii_alphabetic()) && defines(i) => {
                out.insert((stmt, t.to_ascii_uppercase()));
                if lists.last() != Some(&depth) {
                    lists.push(depth);
                }
            }
            _ => {}
        }
    }
    out
}

fn relations_in(cleaned: &str, methods: &[Method]) -> Vec<Read> {
    let local = with_names(cleaned);
    let mut stmt = 0usize;
    let mut out = Vec::new();
    let mut prev = String::new();
    let mut expect = false;
    let mut after_into = false; // `INSERT INTO t (cols)`: a `(` after the name is a column list
    // Open `FROM a x, b y, ...` lists, by parenthesis depth (a subquery in the list opens its
    // own). A comma at the innermost list's depth starts the next relation.
    let mut from_lists: Vec<i32> = Vec::new();
    let mut depth: i32 = 0;
    for (i, line) in cleaned.lines().enumerate() {
        let line_no = i + 1;
        let mut j = 0;
        while j < line.len() {
            let c = line[j..].chars().next().unwrap();
            if !is_ident(c) {
                match c {
                    '(' => {
                        expect = false; // subquery or function call, not a relation name
                        depth += 1;
                    }
                    ')' => {
                        depth -= 1;
                        while from_lists.last().is_some_and(|&d| d > depth) {
                            from_lists.pop();
                        }
                    }
                    ',' if from_lists.last() == Some(&depth) => expect = true,
                    ';' => {
                        from_lists.clear();
                        expect = false;
                        depth = 0;
                        stmt += 1;
                    }
                    _ => {}
                }
                j += c.len_utf8();
                continue;
            }
            let (word, end) = ident_at(line, j);
            j = end;
            let upper = word.to_ascii_uppercase();
            if expect {
                expect = false;
                let skip = ["SELECT", "NOWAIT", "OF", "SKIP", "WAIT", "DUAL", "TABLE", "LATERAL", "THE"];
                let next = line[end..].trim_start();
                if !upper.ends_with('_')
                    && !skip.contains(&upper.as_str())
                    && (after_into || !next.starts_with('('))
                    && !next.starts_with('.')
                    && !local.contains(&(stmt, upper.clone()))
                {
                    let in_method = methods.iter().rposition(|m| m.line <= line_no);
                    out.push(Read { relation: upper.clone(), line: line_no, in_method });
                }
            }
            after_into = false;
            if FROM_LIST_END.contains(&upper.as_str()) && from_lists.last() == Some(&depth) {
                from_lists.pop();
            }
            match upper.as_str() {
                "FROM" => {
                    expect = true;
                    if from_lists.last() != Some(&depth) {
                        from_lists.push(depth);
                    }
                }
                "JOIN" => {
                    expect = true;
                    if from_lists.last() == Some(&depth) {
                        from_lists.pop();
                    }
                }
                "UPDATE" if prev != "FOR" => expect = true,
                "INTO" if prev == "INSERT" || prev == "MERGE" => {
                    expect = true;
                    after_into = true;
                }
                _ => {}
            }
            prev = upper;
        }
    }
    out
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_ascii_uppercase().to_string() + c.as_str(),
        None => String::new(),
    }
}

/// Replaces comment and string-literal characters with spaces, keeping newlines
/// so line numbers stay correct.
pub fn blank_comments_and_strings(text: &str) -> String {
    blank(text, false)
}

/// Like `blank_comments_and_strings` but keeps string literals, for showing code. Both put
/// out one character per character read, so their character positions line up.
pub fn blank_comments(text: &str) -> String {
    blank(text, true)
}

fn blank(text: &str, keep_strings: bool) -> String {
    #[derive(PartialEq)]
    enum S {
        Code,
        Line,
        Block,
        Str,
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut s = S::Code;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        match s {
            S::Code => {
                if c == '-' && next == Some('-') {
                    s = S::Line;
                    out.push_str("  ");
                    i += 2;
                    continue;
                } else if c == '/' && next == Some('*') {
                    s = S::Block;
                    out.push_str("  ");
                    i += 2;
                    continue;
                } else if c == '\'' {
                    s = S::Str;
                    out.push(if keep_strings { c } else { ' ' });
                } else {
                    out.push(c);
                }
            }
            S::Line => {
                if c == '\n' {
                    s = S::Code;
                    out.push('\n');
                } else {
                    out.push(' ');
                }
            }
            S::Block => {
                if c == '*' && next == Some('/') {
                    s = S::Code;
                    out.push_str("  ");
                    i += 2;
                    continue;
                }
                out.push(if c == '\n' { '\n' } else { ' ' });
            }
            S::Str => {
                if c == '\'' && next == Some('\'') {
                    out.push_str(if keep_strings { "''" } else { "  " });
                    i += 2;
                    continue;
                } else if c == '\'' {
                    s = S::Code;
                    out.push(if keep_strings { c } else { ' ' });
                } else {
                    out.push(if c == '\n' || keep_strings { c } else { ' ' });
                }
            }
        }
        i += 1;
    }
    out
}

/// `ShopOrder` → `Shop_Order_API`, `ShopOrdUtil` → `Shop_Ord_Util_API`.
pub fn package_name(stem: &str) -> String {
    format!("{}_API", snake_name(stem))
}

/// An LU's package: its model's `DB_PACKAGE_NAME` when set, spelled the IFS way
/// (`LEVEL_0_FORECAST_API` → `Level_0_Forecast_API`, `APP_CONTEXT_SYS` → `App_Context_SYS`),
/// else named after the LU.
pub fn lu_package(lu: &str, renamed: Option<&str>) -> String {
    let Some(r) = renamed else { return package_name(lu) };
    let words: Vec<&str> = r.split('_').collect();
    let last = words.len().saturating_sub(1);
    words
        .iter()
        .enumerate()
        .map(|(i, w)| {
            if i == last && matches!(w.to_ascii_uppercase().as_str(), "API" | "SYS" | "RPI") {
                w.to_ascii_uppercase()
            } else {
                let mut c = w.chars();
                c.next().map(|f| f.to_ascii_uppercase().to_string() + &c.as_str().to_ascii_lowercase()).unwrap_or_default()
            }
        })
        .collect::<Vec<_>>()
        .join("_")
}

/// `GetDefaultSite` → `Get_Default_Site` (IFS PascalCase → Snake_Case). Every capital
/// starts a word, so acronyms split letter by letter: `JobKPI` → `Job_K_P_I`, as IFS
/// names its packages, tables and .plsvc methods.
pub fn snake_name(stem: &str) -> String {
    let mut out = String::new();
    let mut prev: Option<char> = None;
    for c in stem.chars() {
        if c.is_ascii_uppercase() && prev.is_some_and(|p| p != '_') {
            out.push('_');
        }
        out.push(c);
        prev = Some(c);
    }
    out
}

/// The older reading that keeps acronyms whole (`GetOCTResult` → `Get_OCT_Result`), still
/// seen in some hand-written .plsvc method names.
pub fn snake_name_grouped(stem: &str) -> String {
    let chars: Vec<char> = stem.chars().collect();
    let mut out = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if i > 0 && c.is_ascii_uppercase() {
            let prev = chars[i - 1];
            let next_lower = chars.get(i + 1).is_some_and(|n| n.is_ascii_lowercase());
            if prev.is_ascii_lowercase() || prev.is_ascii_digit() || (prev.is_ascii_uppercase() && next_lower) {
                out.push('_');
            }
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_to_api_and_sys_packages_but_not_component_flags() {
        let got = calls_in("IF Component_Order_SYS.INSTALLED AND Error_SYS.Check(x) THEN Shop_Order_API.Get(y); Client_SYS.Clear_Attr(a_); END IF;");
        let got: Vec<String> = got.into_iter().map(|(p, m)| format!("{p}.{m}")).collect();
        assert_eq!(got, ["ERROR_SYS.Check", "SHOP_ORDER_API.Get", "CLIENT_SYS.Clear_Attr"]);
    }

    #[test]
    fn package_level_declarations_but_not_method_locals() {
        let src = "layer Core;\n\n  Max_Lines CONSTANT NUMBER := 1;\nTYPE Line_Tab IS TABLE OF NUMBER;\nSUBTYPE Id IS VARCHAR2(10);\nCURSOR get_all IS SELECT 1 FROM dual;\nbad_input EXCEPTION;\ncache_ VARCHAR2(10);\n\nFUNCTION Get_It RETURN NUMBER\nIS\n   local_ NUMBER;\nBEGIN\n   IF local_ IS NULL THEN\n      NULL;\n   END IF;\n   RETURN local_;\nEND Get_It;\n\nafter_ NUMBER;\n";
        let names: Vec<_> = parse(src).decls.into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["Max_Lines", "Line_Tab", "Id", "get_all", "bad_input", "cache_", "after_"]);
    }

    #[test]
    fn finds_table_and_view_reads() {
        let src = "PROCEDURE Release__ (order_no_ IN VARCHAR2)\nIS\n   CURSOR c IS\n      SELECT contract FROM shop_order_tab s\n      JOIN user_allowed_site_pub u ON u.contract = s.contract\n      FOR UPDATE NOWAIT;\nBEGIN\n   UPDATE shop_order_tab SET rowstate = 'Released';\n   INSERT INTO shop_order_hist_tab (order_no) VALUES (order_no_);\n   SELECT COUNT(*) INTO n_ FROM (SELECT 1 FROM dual);\n   x_ := EXTRACT(YEAR FROM date_);\nEND Release__;\n";
        let p = parse(src);
        let r: Vec<_> = p.reads.iter().map(|r| r.relation.as_str()).collect();
        assert_eq!(r, ["SHOP_ORDER_TAB", "USER_ALLOWED_SITE_PUB", "SHOP_ORDER_TAB", "SHOP_ORDER_HIST_TAB"]);
        assert!(p.reads.iter().all(|r| r.in_method == Some(0)));
    }

    #[test]
    fn comma_separated_from_lists() {
        let src = "SELECT a.x, NVL(b.y, 0), Some_API.Get(a.z, b.w)\n\
                   FROM   shop_ord_tab a, shop_order_operation_tab b,\n       (SELECT 1 c FROM dual) d, work_center_tab w\n\
                   WHERE  a.order_no = b.order_no AND x IN (1, 2);\n\
                   SELECT q FROM part_tab p WHERE p.a = 1 ORDER BY 1, 2;\n";
        let r = relations(&blank_comments_and_strings(src));
        let names: Vec<&str> = r.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["SHOP_ORD_TAB", "SHOP_ORDER_OPERATION_TAB", "WORK_CENTER_TAB", "PART_TAB"]);
        assert_eq!(r[2].1, 3);
    }

    #[test]
    fn package_names() {
        assert_eq!(package_name("ShopOrder"), "Shop_Order_API");
        assert_eq!(package_name("ShopOrdUtil"), "Shop_Ord_Util_API");
        assert_eq!(package_name("UserAllowedSite"), "User_Allowed_Site_API");
        assert_eq!(lu_package("Level0Forecast", Some("LEVEL_0_FORECAST_API")), "Level_0_Forecast_API");
        assert_eq!(lu_package("AppContext", Some("APP_CONTEXT_SYS")), "App_Context_SYS");
        assert_eq!(lu_package("ShopOrder", None), "Shop_Order_API");
        // Every capital starts a word, acronyms included.
        assert_eq!(package_name("JobKPI"), "Job_K_P_I_API");
        assert_eq!(snake_name("PAvAircraftWP"), "P_Av_Aircraft_W_P");
        assert_eq!(snake_name_grouped("GetOCTResult"), "Get_OCT_Result");
    }

    #[test]
    fn with_clause_names_are_not_relations() {
        let src = "CURSOR c IS\n   WITH late AS (SELECT order_no FROM shop_order_tab WHERE x = 1),\n\
                   counted (n) AS\n   (SELECT COUNT(*) FROM late l JOIN late m ON 1 = 1)\n\
                   SELECT n FROM counted, part_tab p START WITH a = 1 CONNECT BY PRIOR a = b;\n\
                   SELECT 1 FROM late;\n";
        let r = relations(&blank_comments_and_strings(src));
        let names: Vec<&str> = r.iter().map(|(n, _)| n.as_str()).collect();
        // `late` is a table again in the next statement, where no WITH defines it.
        assert_eq!(names, ["SHOP_ORDER_TAB", "PART_TAB", "LATE"]);
    }

    #[test]
    fn finds_methods_calls_and_guards() {
        let src = r#"
-----------------------------------------------------------------------------
--  Logical unit: ShopOrder
--  Component:    SHPORD
-----------------------------------------------------------------------------
layer Cust;

@Override
PROCEDURE Check_Insert___ (
   newrec_ IN OUT shop_order_tab%ROWTYPE )
IS
   -- Fake_API.Not_A_Call(x) in a comment
   msg_ VARCHAR2(100) := 'Fake_API.Not_A_Call too';
BEGIN
   super(newrec_);
   User_Allowed_Site_API.Exist(newrec_.contract);
   $IF Component_Proj_SYS.INSTALLED $THEN
      Project_API.Exist(newrec_.project_id);
   $ELSE
      Inventory_Part_API.Get_Description(newrec_.contract, newrec_.part_no);
   $END
END Check_Insert___;

@DynamicComponentDependency PROJ
FUNCTION Get_Project_Name (
   project_id_ IN VARCHAR2 ) RETURN VARCHAR2
IS
BEGIN
   RETURN Project_API.Get_Name(project_id_);
END Get_Project_Name;
"#;
        let p = parse(src);
        // The `--  Component:` comment isn't read; the folder decides.
        assert_eq!(p.component, None);
        assert_eq!(p.layer.as_deref(), Some("Cust"));
        assert_eq!(p.methods.len(), 2);
        assert_eq!(p.methods[0].modifier.as_deref(), Some("Override"));
        assert_eq!(p.methods[1].dynamic.as_deref(), Some("PROJ"));
        let calls: Vec<_> = p.calls.iter().filter(|c| !c.package.is_empty()).map(|c| (c.package.as_str(), c.guard.as_deref())).collect();
        assert_eq!(
            calls,
            vec![
                ("USER_ALLOWED_SITE_API", None),
                ("PROJECT_API", Some("PROJ")),
                ("INVENTORY_PART_API", None),
                ("PROJECT_API", None),
            ]
        );
        assert_eq!(p.calls.last().unwrap().in_method, Some(1));
        // `super(newrec_)` has no underscore; `END Check_Insert___;` is not a call.
        assert!(p.calls.iter().all(|c| !c.package.is_empty() || c.method != "Check_Insert___"));
        let local = parse("PROCEDURE A__ IS\nBEGIN\n   Check_Insert___(rec_);\n   x_ := Get_Name(id_);\n   Do_It;\nEND A__;\n");
        let names: Vec<_> = local.calls.iter().map(|c| c.method.as_str()).collect();
        assert_eq!(names, ["Check_Insert___", "Get_Name", "Do_It"]);
    }

    #[test]
    fn guards_hold_every_component_the_ifs_around_a_call_guarantee() {
        // Issue #23: all of an AND, outer $IFs, a $ELSIF, a condition over two lines, and every
        // annotation on a method. OR and NOT keep the first component only, as before (#25).
        let src = r#"
PROCEDURE A IS
BEGIN
   $IF Component_Tietex_SYS.INSTALLED AND Component_Shpord_SYS.INSTALLED $THEN
      Dispatch_List_Filter_API.Exists(x_);
   $END
   $IF (Component_Proj_SYS.INSTALLED) AND (Component_Order_SYS.INSTALLED) $THEN
      $IF Component_Loc_SYS.INSTALLED $THEN
         Request_Address_API.New(x_);
      $ELSE
         Customer_Order_API.Get(x_);
      $END
   $END
   $IF Component_Taxled_SYS.INSTALLED $THEN
      Tax_Book_API.Get(x_);
   $ELSIF Component_Invoic_SYS.INSTALLED $THEN
      Invoice_API.Get(x_);
   $ELSE
      Company_API.Get(x_);
   $END
   $IF Component_Purch_SYS.INSTALLED AND
       Component_Supsch_SYS.INSTALLED $THEN
      Supplier_Scheduler_API.Create(x_);
   $END
   $IF Component_Crm_SYS.INSTALLED OR Component_Srm_SYS.INSTALLED $THEN
      Business_Mail_API.Get(x_);
   $END
   $IF NOT Component_Mfgstd_SYS.INSTALLED $THEN
      Work_Center_API.Get(x_);
   $END
END A;

@DynamicComponentDependency PURCH
@DynamicComponentDependency INVENT
FUNCTION B RETURN VARCHAR2 IS
BEGIN
   RETURN Purchase_Part_API.Get(x_);
END B;
"#;
        let p = parse(src);
        let guards: Vec<_> = p.calls.iter().filter(|c| !c.package.is_empty()).map(|c| (c.package.as_str(), c.guards.join(" "))).collect();
        assert_eq!(
            guards,
            vec![
                ("DISPATCH_LIST_FILTER_API", "TIETEX SHPORD".into()),
                ("REQUEST_ADDRESS_API", "LOC PROJ ORDER".into()),
                ("CUSTOMER_ORDER_API", "PROJ ORDER".into()),
                ("TAX_BOOK_API", "TAXLED".into()),
                ("INVOICE_API", "INVOIC".into()),
                ("COMPANY_API", "".into()),
                ("SUPPLIER_SCHEDULER_API", "PURCH SUPSCH".into()),
                ("BUSINESS_MAIL_API", "CRM".into()),
                ("WORK_CENTER_API", "MFGSTD".into()),
                ("PURCHASE_PART_API", "".into()),
            ]
        );
        assert_eq!(p.methods[1].dynamic.as_deref(), Some("INVENT"));
        assert_eq!(p.methods[1].dynamic_all, ["PURCH", "INVENT"]);
    }

    #[test]
    fn component_comes_from_the_header_not_a_field() {
        let src = "--  Component:    ENTERP\nlayer Core;\nTYPE Rec IS RECORD (\n   component        VARCHAR2(30),\n   layer            VARCHAR2(10) );\n";
        let p = parse(src);
        assert_eq!((p.component.as_deref(), p.layer.as_deref()), (None, Some("Core")));
        assert_eq!(parse("component SHPORD;\nlayer Cust;\n").component.as_deref(), Some("SHPORD"));
    }

    #[test]
    fn cursors_are_not_calls() {
        let src = "CURSOR get_all_lines IS SELECT 1 FROM dual;\n\
                   PROCEDURE A__ IS\n   CURSOR get_desc (id_ VARCHAR2) IS SELECT 1 FROM dual;\nBEGIN\n\
                   \x20  OPEN get_desc(x_);\n   CLOSE get_desc;\n   FOR r_ IN get_desc(x_) LOOP\n      NULL;\n   END LOOP;\n\
                   \x20  FOR r_ IN get_all_lines(x_) LOOP\n      NULL;\n   END LOOP;\n   OPEN other_cur;\nEND A__;\n\
                   PROCEDURE B__ IS\nBEGIN\n   Get_Desc(y_);\nEND B__;\n";
        let p = parse(src);
        let names: Vec<_> = p.calls.iter().map(|c| (c.method.as_str(), c.in_method)).collect();
        // A's cursor is local to A, so B's Get_Desc is a call; the package's cursor isn't one.
        // `other_cur` is declared nowhere here, but follows OPEN.
        assert_eq!(names, [("Get_Desc", Some(1))]);

        // A package-level cursor and a procedure can share a name: a statement is the procedure.
        let src = "CURSOR Get_Alternates___ (part_ VARCHAR2) IS SELECT 1 FROM dual;\n\
                   PROCEDURE Get_Alternates___ (part_ VARCHAR2) IS\nBEGIN\n   NULL;\nEND Get_Alternates___;\n\
                   PROCEDURE C__ IS\nBEGIN\n   Get_Alternates___(\n      part_);\n\
                   \x20  FOR r_ IN Get_Alternates___(part_) LOOP\n      UPDATE t SET x = 1 WHERE CURRENT OF Get_Alternates___;\n   END LOOP;\nEND C__;\n";
        let p = parse(src);
        let lines: Vec<_> = p.calls.iter().map(|c| (c.method.as_str(), c.line)).collect();
        assert_eq!(lines, [("Get_Alternates___", 8)]);
    }
}

impl crate::codec::Codec for Method {
    fn enc(&self, w: &mut Vec<u8>) {
        (self.kind == "function").enc(w);
        self.name.enc(w);
        self.line.enc(w);
        self.modifier.enc(w);
        self.dynamic.enc(w);
        self.dynamic_all.enc(w);
    }
    fn dec(r: &mut crate::codec::Reader) -> Result<Self, String> {
        use crate::codec::Codec;
        Ok(Method {
            kind: if bool::dec(r)? { "function" } else { "procedure" },
            name: Codec::dec(r)?,
            line: Codec::dec(r)?,
            modifier: Codec::dec(r)?,
            dynamic: Codec::dec(r)?,
            dynamic_all: Codec::dec(r)?,
        })
    }
}
crate::codec_struct!(Call { package, method, line, in_method, guard, guards });
crate::codec_struct!(Read { relation, line, in_method });
crate::codec_struct!(ParsedPlsql { component, layer, methods, calls, reads, decls });
