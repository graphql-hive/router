// The schema parser lives in `hive-graphql-doc`, the reference it is checked against here
#[cfg(test)]
mod sdl_matches_graphql_tools {
    use graphql_tools::parser::parse_schema;

    /// Every schema in the repo's fixtures reads the same as graphql-tools reads it, and our
    /// printed text reads back to the same document
    #[test]
    fn same_as_graphql_tools() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
        let mut files = Vec::new();
        for dir in [
            "bin/router/fixture",
            "e2e",
            "lib/graphql-tools/src/parser/tests/schemas",
        ] {
            collect(&std::path::Path::new(root).join(dir), &mut files);
        }
        let mut checked = 0;
        for path in files {
            let text = std::fs::read_to_string(&path).unwrap();
            let Ok(theirs) = parse_schema::<String>(&text) else {
                continue;
            };
            let ours =
                crate::sdl::parse(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            let printed = ours.to_string();
            assert_eq!(
                parse_schema::<String>(&printed).unwrap().to_string(),
                theirs.to_string(),
                "{}",
                path.display()
            );
            assert_eq!(
                crate::sdl::parse(&printed).unwrap(),
                ours,
                "{}",
                path.display()
            );
            checked += 1;
        }
        assert!(checked > 150, "only {checked} schemas");
    }

    fn collect(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                collect(&p, out);
            // the multi-MB bench supergraphs take too long in a debug build
            } else if p.extension().is_some_and(|x| x == "graphql")
                && e.metadata().is_ok_and(|m| m.len() < 1_000_000)
            {
                out.push(p);
            }
        }
    }
}
