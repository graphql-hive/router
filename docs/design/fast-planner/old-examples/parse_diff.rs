// local: texts one parser accepts and the other rejects. Every repo operation, and one-character
// edits of each (a char dropped, a few tokens put in)
use std::path::Path;

fn walk(dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        if name == "target" || name == "node_modules" || name.starts_with('.') {
            continue;
        }
        if p.is_dir() {
            walk(&p, out);
        } else if name.ends_with(".graphql") || name.ends_with(".gql") {
            if let Ok(t) = std::fs::read_to_string(&p) {
                out.push(t);
            }
        }
    }
}

fn verdict(t: &str) -> (bool, bool) {
    let gt = graphql_tools::parser::parse_query::<String>(t).is_ok();
    let ours = hive_router::query_planner::planner::doc::parse(t).is_ok();
    (gt, ours)
}

fn main() {
    let root = std::env::args().nth(1).unwrap_or(".".into());
    let mut files = Vec::new();
    walk(Path::new(&root), &mut files);
    // operations only: what graphql-tools reads as one
    let ops: Vec<String> = files.into_iter().filter(|t| verdict(t).0).collect();
    eprintln!("{} operations", ops.len());
    let inserts = [
        "\u{feff}",
        "é",
        "\"é\"",
        "\"\"\"x\"\"\"",
        "1.5",
        "-0",
        "1e3",
        "$",
        "...",
        "@",
        "#c\n",
        ",",
        "\r",
        "\t",
        "&",
        "|",
        "!",
        "=",
        "[",
        "]",
        "(",
        ")",
        "{",
        "}",
        ":",
        "on",
        "null",
        "true",
    ];
    let mut seen = std::collections::HashSet::new();
    let mut checked = 0usize;
    let mut report = |t: &str| {
        checked += 1;
        let (gt, ours) = verdict(t);
        if gt != ours {
            let short: String = t.to_string();
            if seen.insert(short.clone()) && seen.len() <= 5000 {
                println!("gt={gt} ours={ours} :: {short:?}");
            }
        }
    };
    for t in &ops {
        report(t);
        let chars: Vec<(usize, char)> = t.char_indices().collect();
        let step = (chars.len() / 300).max(1);
        for &(i, c) in chars.iter().step_by(step) {
            let mut d = t.clone();
            d.replace_range(i..i + c.len_utf8(), "");
            report(&d);
            for ins in inserts {
                let mut d = t.clone();
                d.insert_str(i, ins);
                report(&d);
            }
        }
    }
    eprintln!("{checked} texts, {} differ", seen.len());
}
