// local: our SDL parser against graphql-tools over a folder, plus parse time and kept bytes
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::Instant;

struct Count;
static LIVE: AtomicIsize = AtomicIsize::new(0);
unsafe impl GlobalAlloc for Count {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        LIVE.fetch_add(l.size() as isize, Ordering::Relaxed);
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size() as isize, Ordering::Relaxed);
        System.dealloc(p, l)
    }
}
#[global_allocator]
static A: Count = Count;

fn files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            files(&p, out)
        } else if p
            .extension()
            .is_some_and(|x| x == "graphqls" || x == "graphql")
        {
            out.push(p)
        }
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap();
    if mode == "diff" {
        let mut all = Vec::new();
        files(std::path::Path::new(&args.next().unwrap()), &mut all);
        let mut why = std::collections::BTreeMap::<String, usize>::new();
        let (mut same, mut ours_only, mut theirs_only, mut differ) = (0, 0, 0, 0);
        for p in &all {
            let text = std::fs::read_to_string(p).unwrap();
            let theirs = graphql_tools::parser::parse_schema::<String>(&text);
            let ours = hive_router::sdl::parse(&text);
            match (theirs, ours) {
                (Ok(t), Ok(o)) => {
                    let printed = o.to_string();
                    let back = graphql_tools::parser::parse_schema::<String>(&printed)
                        .map(|d| d.to_string());
                    if back.ok().as_deref() == Some(t.to_string().as_str())
                        && hive_router::sdl::parse(&printed).as_ref() == Ok(&o)
                    {
                        same += 1
                    } else {
                        differ += 1;
                        if differ <= 3 {
                            println!("DIFFER {}", p.display())
                        }
                    }
                }
                (Err(e), Ok(_)) => {
                    ours_only += 1;
                    let e = e.to_string();
                    let e = e.replace(char::is_whitespace, " ");
                    *why.entry(
                        e.chars()
                            .filter(|c| !c.is_ascii_digit())
                            .collect::<String>(),
                    )
                    .or_insert(0) += 1;
                }
                (Ok(_), Err(e)) => {
                    theirs_only += 1;
                    if theirs_only <= 3 {
                        println!("THEIRS ONLY {} {e}", p.display())
                    }
                }
                (Err(_), Err(_)) => {}
            }
        }
        for (w, n) in &why {
            println!("{n} x {w}");
        }
        println!("{} files: same {same}, differ {differ}, ours only {ours_only}, theirs only {theirs_only}", all.len());
        return;
    }
    // time: best of 5 parses, and the bytes the document keeps
    let text = std::fs::read_to_string(args.next().unwrap()).unwrap();
    let best = |f: &dyn Fn() -> isize| {
        let mut b = f64::MAX;
        let mut kept = 0;
        for _ in 0..5 {
            let t = Instant::now();
            kept = f();
            b = b.min(t.elapsed().as_secs_f64() * 1e3);
        }
        (b, kept)
    };
    let (t, k) = best(&|| {
        let before = LIVE.load(Ordering::Relaxed);
        let d = graphql_tools::parser::parse_schema::<String>(&text)
            .unwrap()
            .into_static();
        let kept = LIVE.load(Ordering::Relaxed) - before;
        drop(d);
        kept
    });
    println!("graphql-tools: {t:.1} ms, kept {:.1} MB", k as f64 / 1e6);
    let (t, k) = best(&|| {
        let before = LIVE.load(Ordering::Relaxed);
        let d = hive_router::sdl::parse(&text).unwrap();
        let kept = LIVE.load(Ordering::Relaxed) - before;
        drop(d);
        kept
    });
    println!(
        "ours: {t:.1} ms, kept {:.1} MB (+ the text, {:.1} MB)",
        k as f64 / 1e6,
        text.len() as f64 / 1e6
    );
}
