use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, PartialEq, Eq)]
enum Tok {
    Ident(String),
    Str(String),
    Punct(String),
}

fn lex_rust(src: &str) -> Vec<Tok> {
    let (b, mut i, mut out) = (src.as_bytes(), 0, Vec::new());
    while i < b.len() {
        if b[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b[i..].starts_with(b"//") {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b[i..].starts_with(b"/*") {
            let mut d = 1usize;
            i += 2;
            while i < b.len() && d > 0 {
                if b[i..].starts_with(b"/*") {
                    d += 1;
                    i += 2;
                } else if b[i..].starts_with(b"*/") {
                    d -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        let rp = if b[i..].starts_with(b"br") || b[i..].starts_with(b"cr") {
            2
        } else if b[i] == b'r' {
            1
        } else {
            0
        };
        if rp > 0 {
            let mut j = i + rp;
            while b.get(j) == Some(&b'#') {
                j += 1;
            }
            if b.get(j) == Some(&b'"') {
                let (h, st) = (j - i - rp, j + 1);
                j = st;
                while j < b.len()
                    && !(b[j] == b'"'
                        && b.get(j + 1..j + 1 + h)
                            .is_some_and(|t| t.iter().all(|&c| c == b'#')))
                {
                    j += 1;
                }
                out.push(Tok::Str(src[st..j].to_owned()));
                i = (j + 1 + h).min(b.len());
                continue;
            }
        }
        if b[i] == b'"' || b[i..].starts_with(b"b\"") || b[i..].starts_with(b"c\"") {
            let (mut j, mut s) = (i + usize::from(b[i] != b'"') + 1, String::new());
            while j < b.len() && b[j] != b'"' {
                if b[j] == b'\\' && j + 1 < b.len() {
                    match b[j + 1] {
                        b'"' => {
                            s.push('"');
                            j += 2;
                        }
                        b'\\' => {
                            s.push('\\');
                            j += 2;
                        }
                        b'n' | b'r' | b't' => {
                            s.push(' ');
                            j += 2;
                        }
                        _ => {
                            let ch = src[j + 1..].chars().next().unwrap_or(' ');
                            s.push(ch);
                            j += 1 + ch.len_utf8();
                        }
                    }
                } else {
                    let ch = src[j..].chars().next().unwrap_or(' ');
                    s.push(ch);
                    j += ch.len_utf8();
                }
            }
            out.push(Tok::Str(s));
            i = (j + 1).min(b.len());
            continue;
        }
        if b[i] == b'\'' || b[i..].starts_with(b"b'") {
            let q = i + usize::from(b[i] == b'b');
            let rest = &src[q + 1..];
            let end = if rest.starts_with('\\') {
                rest.as_bytes()
                    .get(2..)
                    .and_then(|s| s.iter().take(10).position(|&c| c == b'\''))
                    .map(|o| q + 4 + o)
            } else {
                rest.chars()
                    .next()
                    .filter(|ch| rest.as_bytes().get(ch.len_utf8()) == Some(&b'\''))
                    .map(|ch| q + 2 + ch.len_utf8())
            };
            if let Some(next) = end {
                i = next;
                continue;
            }
        }
        if (b[i..].starts_with(b"r#")
            && b.get(i + 2)
                .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_'))
            || b[i].is_ascii_alphabetic()
            || b[i] == b'_'
        {
            let st = i + if b[i..].starts_with(b"r#") { 2 } else { 0 };
            i = st;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            out.push(Tok::Ident(src[st..i].to_owned()));
        } else if b[i].is_ascii_digit() {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            out.push(Tok::Punct("0".to_owned()));
        } else if b[i..].starts_with(b"::")
            || b[i..].starts_with(b"==")
            || b[i..].starts_with(b"!=")
        {
            out.push(Tok::Punct(src[i..i + 2].to_owned()));
            i += 2;
        } else if b[i].is_ascii() {
            out.push(Tok::Punct(src[i..i + 1].to_owned()));
            i += 1;
        } else {
            i += src[i..].chars().next().map_or(1, char::len_utf8);
        }
    }
    out
}

fn read_attr(tokens: &[Tok], start: usize) -> Option<(bool, &[Tok], usize)> {
    if !matches!(tokens.get(start), Some(Tok::Punct(p)) if p == "#") {
        return None;
    }
    let (inner, mut i) = if matches!(tokens.get(start + 1), Some(Tok::Punct(p)) if p == "!") {
        (true, start + 2)
    } else {
        (false, start + 1)
    };
    if !matches!(tokens.get(i), Some(Tok::Punct(p)) if p == "[") {
        return None;
    }
    let (body, mut d) = (i + 1, 0usize);
    while i < tokens.len() {
        match &tokens[i] {
            Tok::Punct(p) if p == "[" => d += 1,
            Tok::Punct(p) if p == "]" => {
                d -= 1;
                if d == 0 {
                    return Some((inner, &tokens[body..i], i + 1));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn is_test_attr(attr: &[Tok]) -> bool {
    let id = |t: &Tok, s: &str| matches!(t, Tok::Ident(v) if v == s);
    let op = |t: &Tok, s: &str| matches!(t, Tok::Punct(v) if v == s);
    if attr.len() == 4
        && id(&attr[0], "cfg")
        && op(&attr[1], "(")
        && id(&attr[2], "test")
        && op(&attr[3], ")")
    {
        return true;
    }
    let path = attr
        .iter()
        .position(|t| op(t, "("))
        .map_or(attr, |p| &attr[..p]);
    if (path.len() == 1 && id(&path[0], "test"))
        || (path.len() >= 3 && op(&path[path.len() - 2], "::") && id(&path[path.len() - 1], "test"))
    {
        return true;
    }
    let mut d = 0usize;
    attr.len() >= 6
        && id(&attr[0], "cfg")
        && op(&attr[1], "(")
        && id(&attr[2], "all")
        && op(&attr[3], "(")
        && op(&attr[attr.len() - 2], ")")
        && op(&attr[attr.len() - 1], ")")
        && attr[4..attr.len() - 2].iter().any(|t| {
            if op(t, "(") {
                d += 1;
                false
            } else if op(t, ")") {
                d = d.saturating_sub(1);
                false
            } else {
                d == 0 && id(t, "test")
            }
        })
}

fn strip_test_items(tokens: &[Tok]) -> Vec<Tok> {
    let skip_block = |mut i: usize| {
        let mut d = 1usize;
        while i < tokens.len() && d > 0 {
            match &tokens[i] {
                Tok::Punct(p) if p == "{" => d += 1,
                Tok::Punct(p) if p == "}" => d -= 1,
                _ => {}
            }
            i += 1;
        }
        i
    };
    let (mut out, mut frames, mut i) = (Vec::new(), Vec::new(), 0);
    while i < tokens.len() {
        if let Some((inner, attr, next)) = read_attr(tokens, i) {
            if is_test_attr(attr) {
                if inner {
                    if let Some(st) = frames.pop() {
                        out.truncate(st);
                        i = skip_block(next);
                    } else {
                        out.clear();
                        break;
                    }
                } else {
                    i = next;
                    while let Some((false, _, n)) = read_attr(tokens, i) {
                        i = n;
                    }
                    while i < tokens.len() {
                        match &tokens[i] {
                            Tok::Punct(p) if p == "{" => {
                                i = skip_block(i + 1);
                                break;
                            }
                            Tok::Punct(p) if p == ";" => {
                                i += 1;
                                break;
                            }
                            _ => i += 1,
                        }
                    }
                }
            } else {
                out.extend_from_slice(&tokens[i..next]);
                i = next;
            }
            continue;
        }
        match &tokens[i] {
            Tok::Punct(p) if p == "{" => frames.push(out.len()),
            Tok::Punct(p) if p == "}" => {
                frames.pop();
            }
            _ => {}
        }
        out.push(tokens[i].clone());
        i += 1;
    }
    out
}

fn str_has_verb_runas(s: &str) -> bool {
    let (low, mut from) = (s.to_ascii_lowercase(), 0);
    let b = low.as_bytes();
    while let Some(off) = low[from..].find("verb") {
        let (pos, after) = (from + off, from + off + 4);
        let ok_prev = pos == 0
            || !b[pos - 1].is_ascii_alphanumeric()
            || (pos >= 2
                && &low[pos - 2..pos] == "lp"
                && (pos == 2 || !b[pos - 3].is_ascii_alphanumeric()));
        if ok_prev && !b.get(after).is_some_and(u8::is_ascii_alphanumeric) {
            let mut j = after;
            while b
                .get(j)
                .is_some_and(|c| c.is_ascii_whitespace() || b"\"'=:,(".contains(c))
            {
                j += 1;
            }
            if low[j..].starts_with("runas") && !b.get(j + 5).is_some_and(u8::is_ascii_alphanumeric)
            {
                return true;
            }
        }
        from = after;
    }
    false
}

fn has_verb_runas(tokens: &[Tok]) -> bool {
    for (i, tok) in tokens.iter().enumerate() {
        if matches!(tok, Tok::Str(s) if str_has_verb_runas(s)) {
            return true;
        }
        let is_verb = match tok {
            Tok::Str(s) => matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "-verb" | "--verb" | "/verb" | "verb" | "lpverb"
            ),
            Tok::Ident(s) => matches!(s.to_ascii_lowercase().as_str(), "verb" | "lpverb"),
            Tok::Punct(_) => false,
        };
        if !is_verb {
            continue;
        }
        for next in tokens.iter().skip(i + 1).take(7) {
            if matches!(next, Tok::Str(s) if s.trim().eq_ignore_ascii_case("runas")) {
                return true;
            }
            let conn = matches!(next, Tok::Punct(p) if matches!(p.as_str(), "(" | ")" | "[" | "]" | "," | "." | ":" | "=" | "!" | "&"))
                || matches!(next, Tok::Ident(s) if matches!(s.as_str(), "arg" | "args" | "wide" | "w" | "Some" | "PCWSTR"));
            if !conn {
                break;
            }
        }
    }
    false
}

fn collect_rs(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let (path, name) = (
            entry.path(),
            entry.file_name().to_string_lossy().into_owned(),
        );
        if path.is_dir()
            && !matches!(
                name.as_str(),
                "target"
                    | ".git"
                    | "tests"
                    | "benches"
                    | "examples"
                    | "fixtures"
                    | "testdata"
                    | "node_modules"
            )
        {
            collect_rs(&path, out);
        } else if path.is_file()
            && name.ends_with(".rs")
            && name != "tests.rs"
            && !name.ends_with("_test.rs")
            && !name.ends_with("_tests.rs")
        {
            out.push(path);
        }
    }
}

fn strip_and_norm(src: &str, iss: bool) -> String {
    let (b, mut i, mut raw) = (src.as_bytes(), 0, String::with_capacity(src.len()));
    while i < b.len() {
        if b[i] == b'\'' || (!iss && b[i] == b'"') {
            let (q, st) = (b[i], i);
            i += 1;
            while i < b.len() {
                if q == b'"' && b[i] == b'`' && i + 1 < b.len() {
                    i += 1 + src[i + 1..].chars().next().map_or(1, char::len_utf8);
                } else if q == b'\'' && b[i] == b'\'' && b.get(i + 1) == Some(&b'\'') {
                    i += 2;
                } else if b[i] == q {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            raw.push_str(&src[st..i]);
        } else if iss && b[i] == b'{' {
            while i < b.len() && b[i] != b'}' {
                i += 1;
            }
            i = (i + 1).min(b.len());
            raw.push(' ');
        } else if iss && b[i..].starts_with(b"(*") {
            i += 2;
            while i < b.len() && !b[i..].starts_with(b"*)") {
                i += 1;
            }
            i = (i + 2).min(b.len());
            raw.push(' ');
        } else if !iss && b[i..].starts_with(b"<#") {
            i += 2;
            while i < b.len() && !b[i..].starts_with(b"#>") {
                i += 1;
            }
            i = (i + 2).min(b.len());
            raw.push(' ');
        } else if (iss && b[i..].starts_with(b"//")) || (!iss && b[i] == b'#') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else {
            let ch = src[i..].chars().next().unwrap_or(' ');
            raw.push(ch);
            i += ch.len_utf8();
        }
    }
    let (mut out, mut ws) = (String::with_capacity(raw.len()), true);
    for ch in raw.chars() {
        if ch.is_ascii_whitespace() {
            if !ws {
                out.push(' ');
                ws = true;
            }
        } else {
            out.push(ch.to_ascii_lowercase());
            ws = false;
        }
    }
    out
}

fn brace_block(s: &str) -> (&str, &str) {
    let (open, mut d) = (s.find('{').expect("missing '{'"), 0usize);
    for (off, c) in s[open..].bytes().enumerate() {
        if c == b'{' {
            d += 1;
        } else if c == b'}' {
            d -= 1;
            if d == 0 {
                return (&s[open + 1..open + off], &s[open + off + 1..]);
            }
        }
    }
    panic!("unclosed '{{'");
}

fn check_iss(src: &str) {
    let (mut sec, mut low_priv, mut raw_code) = ("", false, String::new());
    for line in src.lines() {
        let t = line.trim();
        if t.len() > 2
            && t.starts_with('[')
            && t.ends_with(']')
            && t[1..t.len() - 1].bytes().all(|c| c.is_ascii_alphabetic())
        {
            sec = if t.eq_ignore_ascii_case("[setup]") {
                "setup"
            } else if t.eq_ignore_ascii_case("[code]") {
                "code"
            } else {
                ""
            };
        } else if sec == "setup"
            && t.split(';')
                .next()
                .unwrap_or("")
                .chars()
                .filter(|c| !c.is_ascii_whitespace())
                .collect::<String>()
                .eq_ignore_ascii_case("privilegesrequired=lowest")
        {
            low_priv = true;
        } else if sec == "code" {
            raw_code.push_str(line);
            raw_code.push('\n');
        }
    }
    assert!(
        low_priv,
        "MyPowerTools.iss must keep PrivilegesRequired=lowest"
    );
    let code = strip_and_norm(&raw_code, true);
    assert!(
        !code.contains("'runas'")
            && !code.contains("shellexec")
            && !str_has_verb_runas(&code)
            && code.matches("--ensure").count() == 1
            && code.matches("--update").count() == 1
    );
    let u = code
        .find("maintenanceverb := '--update'")
        .expect("iss update branch");
    let cond = &code[code[..u].rfind("if ").expect("iss branch if") + 3..u];
    assert!(
        cond.ends_with(" then ")
            && cond.contains("mpt-maintenance.exe")
            && cond.contains("enrolled.json")
            && cond.contains(" or ")
            && !cond.contains(" and ")
    );
    let after = &code[u..];
    let else_pos = after.find(" else ").expect("iss else branch");
    let end = else_pos + after[else_pos..].find(';').expect("iss branch end");
    assert!(
        !after[..else_pos].contains("--ensure")
            && after[else_pos..end].contains("maintenanceverb := '--ensure'")
            && !after[else_pos..end].contains("--update")
    );
    let tail = &after[end..];
    assert!(
        tail.find("exec(maintenanceexe, '--status',")
            .expect("iss status")
            > tail
                .find("exec(maintenanceexe, maintenanceverb,")
                .expect("iss exec")
    );
}

fn check_ps(src: &str) {
    let ps = strip_and_norm(src, false);
    assert!(
        !str_has_verb_runas(&ps)
            && !ps.contains("'runas'")
            && !ps.contains("\"runas\"")
            && !ps.contains("useshellexecute = $true")
    );
    let (fn_body, _) = brace_block(
        &ps[ps
            .find("function invoke-maintenancecheck")
            .expect("Invoke-MaintenanceCheck")..],
    );
    assert!(
        fn_body.contains("$psi.useshellexecute = $false")
            && fn_body.contains("$psi.createnowindow = $true")
    );
    assert_eq!(
        ps.matches("--ensure").count(),
        2,
        "switch-windows-runtime.ps1 must only reference --ensure in allowlist and else branch"
    );
    let after_enr = &ps[ps
        .find("$previouslyenrolled =")
        .expect("$previouslyEnrolled")..];
    let if_pos = after_enr
        .find("if ($previouslyenrolled)")
        .expect("if ($previouslyEnrolled)");
    assert!(
        after_enr[..if_pos].contains("mpt-maintenance.exe")
            && after_enr[..if_pos].contains("enrolled.json")
            && after_enr[..if_pos].contains(" -or ")
            && !after_enr[..if_pos].contains(" -and ")
    );
    let rest = after_enr[if_pos + "if ($previouslyenrolled)".len()..].trim_start();
    assert!(rest.starts_with('{'));
    let (if_body, after_if) = brace_block(rest);
    assert!(
        if_body.contains("invoke-maintenancecheck $staged '--update'")
            && !if_body.contains("--ensure")
    );
    let else_rest = after_if
        .trim_start()
        .strip_prefix("else")
        .expect("else branch")
        .trim_start();
    assert!(else_rest.starts_with('{'));
    let (else_body, after_else) = brace_block(else_rest);
    assert!(
        else_body.contains("invoke-maintenancecheck $staged '--ensure'")
            && !else_body.contains("--update")
            && after_else
                .trim_start()
                .starts_with("invoke-maintenancecheck $staged '--status'")
    );
}

#[test]
fn only_initial_setup_can_request_windows_consent() {
    let desktop = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("desktop dir");
    let mut files = Vec::new();
    for sub in ["apps", "crates", "tools"] {
        if desktop.join(sub).is_dir() {
            collect_rs(&desktop.join(sub), &mut files);
        }
    }
    files.sort();
    let (mut saw_setup, mut scanned) = (false, 0usize);
    for path in files {
        let rel = path
            .strip_prefix(desktop)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let tokens = strip_test_items(&lex_rust(
            &fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {rel}: {e}")),
        ));
        scanned += 1;
        let calls = |n: &str| {
            tokens
                .windows(2)
                .filter(|w| {
                    matches!(&w[0], Tok::Ident(a) if a == n)
                        && matches!(&w[1], Tok::Punct(b) if b == "(")
                })
                .count()
        };
        let has = |n: &str| tokens.iter().any(|t| matches!(t, Tok::Ident(a) if a == n));
        let runas = tokens
            .iter()
            .filter(|t| matches!(t, Tok::Str(s) if s.trim().eq_ignore_ascii_case("runas")))
            .count();
        if rel == "apps/maintenance/src/windows/setup.rs" {
            saw_setup = true;
            assert!(
                calls("ShellExecuteExW") == 1
                    && calls("ShellExecuteW") == 0
                    && runas == 1
                    && has_verb_runas(&tokens),
                "{rel}: expected single ShellExecuteExW runas call"
            );
        } else {
            assert!(
                !has("ShellExecuteExW")
                    && !(has("ShellExecuteW") && runas > 0)
                    && !has_verb_runas(&tokens),
                "{rel}: unexpected Windows elevation trigger"
            );
        }
    }
    assert!(
        saw_setup && scanned > 0,
        "missing apps/maintenance/src/windows/setup.rs"
    );
    check_iss(
        &fs::read_to_string(desktop.join("packaging/windows/MyPowerTools.iss"))
            .expect("read MyPowerTools.iss"),
    );
    check_ps(
        &fs::read_to_string(desktop.join("packaging/windows/switch-windows-runtime.ps1"))
            .expect("read switch-windows-runtime.ps1"),
    );
}
