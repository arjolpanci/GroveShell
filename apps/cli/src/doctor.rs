//! `groveshell-cli doctor`: the recovery tool, in a console.
//!
//! Lists everything GroveShell changes on the desktop, marks what was left
//! behind, and restores it all or one item at a time. The Start menu's
//! "GroveShell Recovery" shortcut opens this. `--restore-all` does the
//! safe restores without asking, for scripts.

use std::io::{BufRead, Write};

use groveshell_common::recovery::{self, Finding, Verdict};

fn mark(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Fine => "  OK  ",
        Verdict::Changed => " FIX  ",
        Verdict::Possibly => "CHECK ",
    }
}

fn print_findings(findings: &[Finding]) {
    println!();
    for (index, f) in findings.iter().enumerate() {
        println!(" {}. [{}] {:<28} {}", index + 1, mark(f.verdict), f.item.title(), f.detail);
    }
    println!();
    println!("   FIX   left behind by GroveShell; safe to restore");
    println!("   CHECK may be GroveShell's doing or your own setting; restore only if you didn't choose it");
    println!();
}

fn print_results(results: &[(recovery::Item, Result<String, String>)]) {
    if results.is_empty() {
        println!("Nothing to restore.");
    }
    for (item, result) in results {
        match result {
            Ok(done) => println!("  {}: {done}", item.title()),
            Err(e) => println!("  {}: couldn't restore ({e})", item.title()),
        }
    }
}

fn read_line() -> Option<String> {
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    match std::io::stdin().lock().read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim().to_lowercase()),
    }
}

/// Offers to quit a running GroveShell, since its changes are in effect
/// on purpose while it runs. Whether it is stopped now.
fn ensure_quit(ask: bool) -> bool {
    if !recovery::shell_running() {
        return true;
    }
    println!("GroveShell is running, so these changes are in effect on purpose.");
    if ask {
        print!("Quit GroveShell now so they can be restored? [y/N] ");
        if read_line().as_deref() != Some("y") {
            return false;
        }
    }
    println!("Quitting GroveShell...");
    crate::quit::quit();
    !recovery::shell_running()
}

pub fn run(restore_all: bool) {
    println!("GroveShell Recovery");
    println!("===================");
    println!("Checks the settings GroveShell changes while it runs and puts back any it left behind.");
    println!("Starting GroveShell again re-applies what it needs, so restoring is always safe.");

    if restore_all {
        if !ensure_quit(false) {
            println!("GroveShell could not be stopped; nothing restored.");
            std::process::exit(1);
        }
        let findings = recovery::inspect();
        print_findings(&findings);
        print_results(&recovery::restore_all(&findings));
        return;
    }

    if !ensure_quit(true) {
        println!();
        print_findings(&recovery::inspect());
        println!("Quit GroveShell (tray icon > Quit GroveShell and close Settings) and run this again to restore.");
        pause();
        return;
    }

    loop {
        let findings = recovery::inspect();
        print_findings(&findings);
        let to_fix = findings.iter().filter(|f| f.verdict == Verdict::Changed).count();
        if findings.iter().all(|f| f.verdict == Verdict::Fine) {
            println!("Everything looks as Windows expects.");
        } else {
            println!("  A        restore everything marked FIX ({to_fix})");
            println!("  1-{}      restore one item", findings.len());
        }
        println!("  E        restart Explorer: applies touchpad swipes or taskbar settings Windows hasn't picked up");
        println!("  R        check again");
        println!("  Q        quit");
        print!("> ");
        let Some(choice) = read_line() else { return };
        match choice.as_str() {
            "a" => print_results(&recovery::restore_all(&findings)),
            "e" => {
                println!("Restarting Explorer (the taskbar disappears for a moment)...");
                match recovery::restart_explorer() {
                    Ok(done) => println!("  {done}"),
                    Err(e) => println!("  {e}"),
                }
            }
            "r" | "" => {}
            "q" => return,
            n => match n.parse::<usize>().ok().and_then(|i| findings.get(i.wrapping_sub(1))) {
                Some(f) if f.verdict == Verdict::Fine => println!("{} is fine already.", f.item.title()),
                Some(f) => {
                    println!("{}...", f.item.fix());
                    print_results(&[(f.item, recovery::restore(f.item))]);
                }
                None => println!("Type A, a number, E, R or Q."),
            },
        }
    }
}

/// Keeps the console open when the tool was started from a shortcut.
fn pause() {
    print!("Press Enter to close.");
    let _ = read_line();
}
