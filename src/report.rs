//! Headless mode: scan and print a size-sorted tree to stdout.

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use crate::format;
use crate::scan::{Progress, scan};
use crate::tree::{NodeId, ROOT, Tree};

#[derive(Debug, PartialEq)]
struct Args {
    path: PathBuf,
    depth: usize,
    top: usize,
}

/// `Ok(None)` asks for help; `Err` is a usage error message.
fn parse_args(args: &[String]) -> Result<Option<Args>, String> {
    let mut path = None;
    let mut depth = 2usize;
    let mut top = 10usize;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let number = |v: Option<&String>| v.and_then(|v| v.parse().ok());
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            "--depth" => depth = number(it.next()).ok_or("--depth needs a number")?,
            "--top" => top = number(it.next()).ok_or("--top needs a number")?,
            p if path.is_none() && !p.starts_with('-') => path = Some(PathBuf::from(p)),
            other => return Err(format!("unexpected argument: {other}")),
        }
    }
    let path = path.ok_or("missing PATH")?;
    Ok(Some(Args { path, depth, top }))
}

pub fn run(args: &[String]) -> ExitCode {
    let Args { path, depth, top } = match parse_args(args) {
        Ok(Some(args)) => args,
        Ok(None) => {
            println!("{}", crate::USAGE);
            return ExitCode::SUCCESS;
        }
        Err(msg) => return usage_error(&msg),
    };
    let root = crate::normalize_path(&path);

    let tree = match scan(&root, &Progress::default()) {
        Ok(Some(tree)) => tree,
        Ok(None) => unreachable!("report scans are never cancelled"),
        Err(e) => {
            eprintln!("error: {}: {e}", root.display());
            return ExitCode::FAILURE;
        }
    };

    let r = tree.node(ROOT);
    println!(
        "{}  {} ({} on disk)  ({} files, {} folders)  scanned in {:.2?}{}{}",
        tree.root_path.display(),
        format::size(r.size),
        format::size(r.allocated),
        format::count(r.files),
        format::count(r.dirs),
        tree.elapsed,
        if tree.from_mft { " from the MFT" } else { "" },
        match tree.errors {
            0 => String::new(),
            n => format!(", {} unreadable", format::count(n)),
        }
    );
    println!("{:>10} {:>10} {:>7}", "size", "on disk", "");
    // A closed pipe (e.g. `| head`) ends the report instead of panicking.
    match print_children(&mut io::stdout().lock(), &tree, ROOT, 1, depth, top) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

fn print_children(
    out: &mut impl Write,
    tree: &Tree,
    id: NodeId,
    level: usize,
    max_depth: usize,
    top: usize,
) -> io::Result<()> {
    if level > max_depth {
        return Ok(());
    }
    let parent = tree.node(id);
    let children = tree.children(id);
    for &c in children.iter().take(top) {
        let node = tree.node(c);
        writeln!(
            out,
            "{:>10} {:>10} {:>6.1}%  {}{}{}{}",
            format::size(node.size),
            format::size(node.allocated),
            format::fraction(node.allocated, parent.allocated) * 100.0,
            "  ".repeat(level - 1),
            tree.name(c),
            if node.is_dir { std::path::MAIN_SEPARATOR_STR } else { "" },
            if node.error { "  [unreadable]" } else { "" },
        )?;
        if node.is_dir {
            print_children(out, tree, c, level + 1, max_depth, top)?;
        }
    }
    let rest = &children[children.len().min(top)..];
    if !rest.is_empty() {
        let bytes: u64 = rest.iter().map(|&c| tree.node(c).size).sum();
        let allocated: u64 = rest.iter().map(|&c| tree.node(c).allocated).sum();
        writeln!(
            out,
            "{:>10} {:>10} {:>6.1}%  {}… {} more",
            format::size(bytes),
            format::size(allocated),
            format::fraction(allocated, parent.allocated) * 100.0,
            "  ".repeat(level - 1),
            format::count(rest.len() as u64),
        )?;
    }
    Ok(())
}

fn usage_error(msg: &str) -> ExitCode {
    eprintln!("error: {msg}\n\n{}", crate::USAGE);
    ExitCode::from(2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{Entry, NO_TIME, TreeBuilder};
    use std::path::MAIN_SEPARATOR;
    use std::time::Duration;

    fn parse(args: &[&str]) -> Result<Option<Args>, String> {
        parse_args(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>())
    }

    fn args(path: &str, depth: usize, top: usize) -> Option<Args> {
        Some(Args { path: PathBuf::from(path), depth, top })
    }

    #[test]
    fn parses_arguments() {
        assert_eq!(parse(&["x"]), Ok(args("x", 2, 10)), "defaults");
        assert_eq!(parse(&["x", "--depth", "3", "--top", "0"]), Ok(args("x", 3, 0)));
        assert_eq!(parse(&["--top", "5", "x"]), Ok(args("x", 2, 5)), "options before PATH");
        assert_eq!(parse(&["--help"]), Ok(None));
        assert_eq!(parse(&["x", "-h"]), Ok(None));
        assert_eq!(parse(&[]), Err("missing PATH".into()));
        assert_eq!(parse(&["x", "--depth"]), Err("--depth needs a number".into()));
        assert_eq!(parse(&["x", "--top", "-1"]), Err("--top needs a number".into()));
        assert_eq!(parse(&["x", "y"]), Err("unexpected argument: y".into()));
        assert_eq!(parse(&["-x"]), Err("unexpected argument: -x".into()));
    }

    /// root/{big.bin, docs/{a.txt, b.txt}, locked/ (unreadable), small.bin}
    fn sample() -> Tree {
        let entry = |name, allocated, is_dir, error| Entry {
            name,
            size: allocated,
            allocated,
            mtime: NO_TIME,
            is_dir,
            error,
        };
        let mut b = TreeBuilder::new(0, entry("root", 0, true, false));
        let first = b.add_children(
            ROOT,
            [
                entry("big.bin", 3072, false, false),
                entry("docs", 0, true, false),
                entry("locked", 0, true, true),
                entry("small.bin", 0, false, false),
            ],
        );
        let docs = first + 1;
        b.add_children(docs, [entry("a.txt", 768, false, false), entry("b.txt", 256, false, false)]);
        b.finish_dir(docs);
        b.finish_dir(first + 2);
        b.finish_dir(ROOT);
        b.finish(PathBuf::from("root"), 1, Duration::ZERO)
    }

    fn render(depth: usize, top: usize) -> Vec<String> {
        let mut out = Vec::new();
        print_children(&mut out, &sample(), ROOT, 1, depth, top).unwrap();
        String::from_utf8(out).unwrap().lines().map(str::to_owned).collect()
    }

    #[test]
    fn prints_a_size_sorted_tree() {
        let lines = render(2, 2);
        let tails: Vec<&str> = lines.iter().map(|l| &l[l.find('%').unwrap() - 5..]).collect();
        assert_eq!(
            tails,
            [
                " 75.0%  big.bin".to_owned(),
                format!(" 25.0%  docs{MAIN_SEPARATOR}"),
                " 75.0%    a.txt".to_owned(),
                " 25.0%    b.txt".to_owned(),
                "  0.0%  … 2 more".to_owned(),
            ]
        );

        let lines = render(1, 10);
        assert_eq!(lines.len(), 4, "no level below --depth 1");
        assert!(lines[2].ends_with(&format!("locked{MAIN_SEPARATOR}  [unreadable]")), "{}", lines[2]);
        let lines = render(1, 0);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].ends_with("100.0%  … 4 more"), "{}", lines[0]);
    }
}
