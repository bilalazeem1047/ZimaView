//! tv-index: build/refresh the library index from one or more Takeout roots.
//!
//!   tv-index scan "D:\Takeout\Google Photos" ["G:\Takeout 2\Google Photos" ...] [--db PATH]
//!   tv-index stats [--db PATH]

use anyhow::Context;
use std::io::Write;
use std::path::PathBuf;
use std::time::Instant;
use tv_core::{db, scan};

fn main() -> anyhow::Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut db_path = db::default_dir().join("library.db");
    if let Some(i) = args.iter().position(|a| a == "--db") {
        db_path = PathBuf::from(args.get(i + 1).context("--db needs a path")?);
        args.drain(i..=i + 1);
    }
    let cmd = args.first().map(String::as_str).unwrap_or("");
    let mut c = db::open(&db_path)?;
    match cmd {
        "scan" if args.len() > 1 => {
            let report_path = db_path.with_file_name("scan-report.txt");
            let mut report = std::fs::File::create(&report_path)?;
            for root in &args[1..] {
                let root = PathBuf::from(root);
                let t = Instant::now();
                eprintln!("scanning {}", root.display());
                let st = scan::scan_root(&mut c, &root, |d, n, f| {
                    eprint!("\r  folders {d}/{n}, files {f}   ");
                    let _ = std::io::stderr().flush();
                })?;
                eprintln!();
                let secs = t.elapsed().as_secs_f64();
                let matched = st.media - st.unmatched.len();
                let mut kinds: Vec<_> = st.by_kind.iter().collect();
                kinds.sort_by(|a, b| b.1.cmp(a.1));
                let summary = format!(
                    "root: {}\nfolders: {}\nmedia: {} ({} videos), unchanged since last scan: {}\n\
                     matched to json: {} ({:.2}%)\nmatch kinds: {:?}\n\
                     json files: {}, orphan json: {}, unparseable json: {}\n\
                     new/changed with GPS: {}, with people: {}\nother files skipped: {}\nremoved since last scan: {}\ntime: {:.1}s\n",
                    root.display(), st.dirs, st.media, st.videos, st.unchanged,
                    matched, if st.media > 0 { matched as f64 * 100.0 / st.media as f64 } else { 0.0 },
                    kinds, st.json_total, st.json_orphans, st.json_parse_errors,
                    st.with_geo, st.with_people, st.other_files, st.removed, secs
                );
                print!("{summary}");
                writeln!(report, "{summary}\n[unmatched media]")?;
                for p in &st.unmatched {
                    writeln!(report, "{}", p.display())?;
                }
                writeln!(report, "\n[orphan json]")?;
                for p in &st.orphan_jsons {
                    writeln!(report, "{}", p.display())?;
                }
                writeln!(report)?;
            }
            print_stats(&c)?;
            println!("db: {}\nreport: {}", db_path.display(), report_path.display());
        }
        "stats" => print_stats(&c)?,
        _ => {
            eprintln!("usage: tv-index scan <takeout root>... [--db PATH]\n       tv-index stats [--db PATH]");
            std::process::exit(2);
        }
    }
    Ok(())
}

fn print_stats(c: &rusqlite_reexport::Connection) -> anyhow::Result<()> {
    let q = |sql: &str| -> anyhow::Result<i64> { Ok(c.query_row(sql, [], |r| r.get(0))?) };
    println!("--- library ---");
    println!("media rows:        {}", q("SELECT COUNT(*) FROM media")?);
    println!("unique (deduped):  {}", q("SELECT COUNT(DISTINCT dedupe_key) FROM media")?);
    println!("with GPS:          {}", q("SELECT COUNT(*) FROM media WHERE lat IS NOT NULL")?);
    println!("people:            {}", q("SELECT COUNT(*) FROM people")?);
    println!("time from mtime:   {}", q("SELECT COUNT(*) FROM media WHERE taken_src='mtime'")?);
    let mut s = c.prepare(
        "SELECT p.name, COUNT(*) n FROM people p JOIN media_people mp ON mp.person_id=p.id GROUP BY p.id ORDER BY n DESC LIMIT 15",
    )?;
    let rows = s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
    for r in rows {
        let (n, k) = r?;
        println!("  {k:>6}  {n}");
    }
    Ok(())
}

mod rusqlite_reexport {
    pub use tv_core::db::Connection;
}
