//! Headless mode: scan and print a size-sorted tree to stdout.

use std::path::PathBuf;
use std::process::ExitCode;

use crate::format;
use crate::scan::{Progress, scan};
use crate::tree::{NodeId, ROOT, Tree};

pub fn run(args: &[String]) -> ExitCode {
    let mut path = None;
    let mut depth = 2usize;
    let mut top = 10usize;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let number = |v: Option<&String>| v.and_then(|v| v.parse().ok());
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{}", crate::USAGE);
                return ExitCode::SUCCESS;
            }
            "--depth" => match number(it.next()) {
                Some(n) => depth = n,
                None => return usage_error("--depth needs a number"),
            },
            "--top" => match number(it.next()) {
                Some(n) => top = n,
                None => return usage_error("--top needs a number"),
            },
            p if path.is_none() && !p.starts_with('-') => path = Some(PathBuf::from(p)),
            other => return usage_error(&format!("unexpected argument: {other}")),
        }
    }
    let Some(path) = path else {
        return usage_error("missing PATH");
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
    print_children(&tree, ROOT, 1, depth, top);
    ExitCode::SUCCESS
}

fn print_children(tree: &Tree, id: NodeId, level: usize, max_depth: usize, top: usize) {
    if level > max_depth {
        return;
    }
    let parent = tree.node(id);
    let children = tree.children(id);
    for &c in children.iter().take(top) {
        let node = tree.node(c);
        println!(
            "{:>10} {:>10} {:>6.1}%  {}{}{}{}",
            format::size(node.size),
            format::size(node.allocated),
            format::fraction(node.allocated, parent.allocated) * 100.0,
            "  ".repeat(level - 1),
            tree.name(c),
            if node.is_dir { std::path::MAIN_SEPARATOR_STR } else { "" },
            if node.error { "  [unreadable]" } else { "" },
        );
        if node.is_dir {
            print_children(tree, c, level + 1, max_depth, top);
        }
    }
    let rest = &children[children.len().min(top)..];
    if !rest.is_empty() {
        let bytes: u64 = rest.iter().map(|&c| tree.node(c).size).sum();
        let allocated: u64 = rest.iter().map(|&c| tree.node(c).allocated).sum();
        println!(
            "{:>10} {:>10} {:>6.1}%  {}… {} more",
            format::size(bytes),
            format::size(allocated),
            format::fraction(allocated, parent.allocated) * 100.0,
            "  ".repeat(level - 1),
            format::count(rest.len() as u64),
        );
    }
}

fn usage_error(msg: &str) -> ExitCode {
    eprintln!("error: {msg}\n\n{}", crate::USAGE);
    ExitCode::from(2)
}
