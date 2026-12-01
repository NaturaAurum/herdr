use crate::client::inspectors::usage;
use clap::{Arg, Command};
use std::io::{self, Read};

pub(super) fn command() -> Command {
    Command::new("usage")
        .about("Manage usage accounts linked to herdrd")
        .subcommand_required(true)
        .subcommand(Command::new("list").about("List herdrd-owned account IDs"))
        .subcommand(
            Command::new("refresh")
                .about("Fetch current limits for a supported fork-owned account")
                .arg(Arg::new("account").required(true)),
        )
        .subcommand(
            Command::new("label")
                .about("Name a linked account in the footer and Usage panel (empty to reset)")
                .arg(Arg::new("account").required(true))
                .arg(Arg::new("name").required(true)),
        )
        .subcommand(
            Command::new("link")
                .about("Connect a new account for automatic usage refresh")
                .after_help("Claude, Codex, OpenCode and Grok use separate fork logins. Cursor needs an explicit session token. Antigravity uses the current agy login.")
                .arg(Arg::new("provider").required(true).value_parser([
                    "claude",
                    "codex",
                    "opencode",
                    "grok",
                    "cursor",
                    "antigravity",
                ])),
        )
        .subcommand(
            Command::new("relink")
                .about("Sign in again and refresh usage without changing the account ID or label")
                .arg(Arg::new("account").required(true)),
        )
        .subcommand(
            Command::new("report")
                .about("Read a nonsecret usage report as JSON from stdin")
                .arg(Arg::new("account").required(true)),
        )
        .subcommand(
            Command::new("remove")
                .about("Remove a fork account and its isolated login")
                .arg(Arg::new("account").required(true)),
        )
}

pub(super) fn run(args: &[String]) -> io::Result<i32> {
    let matches = match command().no_binary_name(true).try_get_matches_from(args) {
        Ok(matches) => matches,
        Err(err) => {
            eprint!("{err}");
            return Ok(2);
        }
    };
    let result = match matches.subcommand() {
        Some(("list", _)) => usage::owned().map(|accounts| {
            for (id, provider) in accounts {
                println!("{id}\t{provider}");
            }
        }),
        Some(("link", m)) => {
            usage::link(m.get_one::<String>("provider").expect("required provider"))
                .map(|id| println!("{id}"))
        }
        Some(("relink", m)) => {
            let id = m.get_one::<String>("account").expect("required account");
            usage::relink(id).map(|()| println!("{id}"))
        }
        Some(("refresh", m)) => {
            usage::refresh(m.get_one::<String>("account").expect("required account"))
        }
        Some(("label", m)) => usage::label(
            m.get_one::<String>("account").expect("required account"),
            m.get_one::<String>("name").expect("required name"),
        ),
        Some(("report", m)) => {
            let mut json = String::new();
            io::stdin().take(1_048_577).read_to_string(&mut json)?;
            if json.len() > 1_048_576 {
                Err("Report exceeds 1 MiB".to_owned())
            } else {
                usage::report(
                    m.get_one::<String>("account").expect("required account"),
                    &json,
                )
            }
        }
        Some(("remove", m)) => {
            usage::remove(m.get_one::<String>("account").expect("required account"))
        }
        _ => return Ok(2),
    };
    match result {
        Ok(()) => Ok(0),
        Err(error) => {
            eprintln!("{error}");
            Ok(1)
        }
    }
}
