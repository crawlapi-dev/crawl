//! `crawl keys list | create | revoke`, through the app's `/api/cli/keys` with a CLI key.

use std::io::{BufRead, IsTerminal, Write};

use reqwest::Method;

use crate::api::{self, Client};
use crate::app::{self, body, call, show};
use crate::args::KeysCommand;
use crate::codes::Exit;
use crate::output;
use crate::problem::Problem;
use crate::session::Session;
use crate::table::{self, Align};
use crate::wire::{ApiKey, CreateKey, CreatedKey, KeyList};

const UUID_CHARS: usize = 36;
/// Bounds on a key's labels (`MAX_KEY_NAME_CHARS`, `MAX_KEY_DESCRIPTION_CHARS`), counted
/// as UTF-16 code units.
pub const MAX_KEY_NAME_CHARS: usize = 64;
pub const MAX_KEY_DESCRIPTION_CHARS: usize = 200;

pub async fn run(session: &Session, command: &KeysCommand) -> Exit {
    let action = match command {
        KeysCommand::List => "list your keys",
        KeysCommand::Create { .. } => "create a key",
        KeysCommand::Revoke { .. } => "revoke the key",
    };
    let result = async {
        let (_, client, _) = session.account_client()?;
        match command {
            KeysCommand::List => list(session, &client).await,
            KeysCommand::Create { name, description } => {
                create(session, &client, name, description).await
            }
            KeysCommand::Revoke { key, yes } => revoke(session, &client, key, *yes).await,
        }
    }
    .await;
    app::finish(session, action, result)
}

async fn list(session: &Session, client: &Client) -> Result<(), Problem> {
    let value = call(client, Method::GET, "/keys", None, api::READ).await?;
    show(session, value, |list: KeyList| {
        let mut keys: Vec<&ApiKey> = list.keys.iter().collect();
        keys.sort_by_key(|key| !key.active);
        let rows: Vec<Vec<String>> = keys.into_iter().map(row).collect();
        table::print(
            &[
                ("PREFIX", Align::Left),
                ("NAME", Align::Left),
                ("SCOPE", Align::Left),
                ("STATUS", Align::Left),
                ("CREATED (UTC)", Align::Left),
                ("LAST USED (UTC)", Align::Left),
                ("ID", Align::Left),
            ],
            &rows,
        );
    })
}

fn row(key: &ApiKey) -> Vec<String> {
    vec![
        format!("{}…", key.prefix),
        key.name.clone(),
        key.scope.clone(),
        if key.active { "active" } else { "revoked" }.to_owned(),
        table::when(&key.created_at),
        key.last_used_at
            .as_deref()
            .map_or_else(|| "never".to_owned(), table::when),
        key.id.clone(),
    ]
}

async fn create(
    session: &Session,
    client: &Client,
    name: &str,
    description: &str,
) -> Result<(), Problem> {
    labels_fit(name, description)?;
    let request = CreateKey { name, description };
    let value = call(client, Method::POST, "/keys", body(&request), api::ONCE).await?;
    show(session, value, |created: CreatedKey| {
        output::answer_line(&created.key);
        let note = format!(
            "Created {} key \"{}\" ({}…). Store it now: it is shown only this once.",
            created.scope, created.name, created.prefix
        );
        output::note(output::OK, "✓", &note);
    })
}

async fn revoke(
    session: &Session,
    client: &Client,
    wanted: &str,
    yes: bool,
) -> Result<(), Problem> {
    let list: KeyList = client.app(Method::GET, "/keys", None, api::READ).await?;
    let key = pick(&list.keys, wanted)?;
    let label = label(key);
    let own = client.carries(&key.prefix);
    if !yes {
        if !std::io::stdin().is_terminal() {
            return Err(Problem::usage(format!(
                "Revoking {label} needs --yes when no one can confirm it."
            )));
        }
        let warning = if own {
            "Warning: this is the key currently in use on this machine! "
        } else {
            ""
        };
        eprint!("{warning}Revoke {label}? It stops working everywhere at once. [y/N] ");
        let _ = std::io::stderr().flush();
        let mut answer = String::new();
        let _ = std::io::stdin().lock().read_line(&mut answer);
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            output::note(output::WARN, "!", "Not revoked.");
            return Ok(());
        }
    }
    let value = call(
        client,
        Method::DELETE,
        &format!("/keys/{}", key.id),
        None,
        api::ONCE,
    )
    .await?;
    show(session, value, |_: crate::wire::Revoked| {
        output::note(output::OK, "✓", &format!("Revoked {label}."));
        if own {
            output::note(
                output::WARN,
                "!",
                "That was this machine's key; run `crawl login` to sign in with a new one.",
            );
        }
    })
}

fn label(key: &ApiKey) -> String {
    format!("{}… \"{}\" ({})", key.prefix, key.name, key.scope)
}

/// Server bounds for a key's name and description, checked locally first: trimmed,
/// then measured and checked for controls.
fn labels_fit(name: &str, description: &str) -> Result<(), Problem> {
    let fits = |text: &str, min: usize, max: usize, label: &str| {
        let trimmed = text.trim();
        let length = trimmed.encode_utf16().count();
        if (min..=max).contains(&length) && !trimmed.chars().any(|ch| ch < ' ' || ch == '\u{7f}') {
            Ok(())
        } else {
            Err(Problem::usage(format!(
                "--{label} must be {min} to {max} characters with no control characters."
            )))
        }
    };
    fits(name, 1, MAX_KEY_NAME_CHARS, "name")?;
    fits(description, 0, MAX_KEY_DESCRIPTION_CHARS, "description")
}

/// The active key by its id, or by the one prefix that starts with what was typed; a key that
/// is already revoked is told so, whichever way it was named.
fn pick<'a>(keys: &'a [ApiKey], wanted: &str) -> Result<&'a ApiKey, Problem> {
    let wanted = wanted.trim().trim_end_matches('…');
    let named: Vec<&ApiKey> = keys
        .iter()
        .filter(|key| {
            !wanted.is_empty()
                && ((wanted.len() == UUID_CHARS && key.id.eq_ignore_ascii_case(wanted))
                    || key.prefix.starts_with(wanted))
        })
        .collect();
    let active: Vec<&ApiKey> = named.iter().copied().filter(|key| key.active).collect();
    match (active.as_slice(), named.as_slice()) {
        ([key], _) => Ok(key),
        ([], []) => Err(Problem::local(
            "NOT_FOUND",
            format!("No active key matches `{wanted}`; see `crawl keys list`."),
        )),
        ([], [revoked]) => Err(Problem::local(
            "NOT_FOUND",
            format!("Key {} is already revoked.", label(revoked)),
        )),
        ([], _) => Err(Problem::local(
            "NOT_FOUND",
            format!("`{wanted}` matches only keys already revoked; see `crawl keys list`."),
        )),
        (many, _) => Err(Problem::usage(format!(
            "`{wanted}` matches {} keys; give more of the prefix, or the id.",
            many.len()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(id: &str, prefix: &str, active: bool) -> ApiKey {
        ApiKey {
            id: id.to_owned(),
            prefix: prefix.to_owned(),
            name: String::new(),
            scope: "scrape".to_owned(),
            active,
            created_at: "2026-01-01T00:00:00.000Z".to_owned(),
            last_used_at: None,
        }
    }

    #[test]
    fn invalid_key_labels_are_refused_locally() {
        assert!(labels_fit("ci", "").is_ok());
        assert!(labels_fit("ci\n", "\tnightly ").is_ok());
        assert!(labels_fit(&"é".repeat(64), &"x".repeat(200)).is_ok());
        for (name, description) in [
            ("   ", ""),
            (&*"x".repeat(65), ""),
            ("a\tb", ""),
            ("a\nb", ""),
            ("ci", &*"x".repeat(201)),
        ] {
            assert_eq!(
                labels_fit(name, description).unwrap_err().exit(),
                Exit::Usage,
                "{name:?}"
            );
        }
    }

    #[test]
    fn a_key_is_found_by_id_or_by_a_unique_prefix() {
        let id = "11111111-1111-1111-1111-111111111111";
        let keys = [
            key(id, "ck_AbCd123", true),
            key("2", "ck_AbXy999", true),
            key("3", "ck_Zz00000", false),
        ];

        assert_eq!(pick(&keys, id).unwrap().prefix, "ck_AbCd123");
        assert_eq!(pick(&keys, "ck_AbC").unwrap().id, id);
        assert_eq!(pick(&keys, "ck_AbXy999…").unwrap().id, "2");
        assert_eq!(pick(&keys, "ck_Ab").unwrap_err().exit(), Exit::Usage);
        assert_eq!(pick(&keys, "").unwrap_err().code, "NOT_FOUND");
        assert_eq!(crate::codes::exit_for("NOT_FOUND", false), Exit::Final);
    }

    #[test]
    fn a_revoked_key_is_told_so_by_id_and_by_prefix_alike() {
        let id = "33333333-3333-3333-3333-333333333333";
        let keys = [
            key("1", "ck_AbCd123", true),
            key(id, "ck_Zz00000", false),
            key("4", "ck_Yy00000", false),
            key("5", "ck_Yy11111", false),
            key("6", "ck_Xx00000", false),
            key("7", "ck_Xx11111", true),
        ];

        for wanted in [id, "ck_Zz", "ck_Zz00000…"] {
            let refused = pick(&keys, wanted).unwrap_err();
            assert_eq!(refused.code, "NOT_FOUND");
            assert_eq!(
                refused.message,
                "Key ck_Zz00000… \"\" (scrape) is already revoked."
            );
        }
        let only_revoked = pick(&keys, "ck_Yy").unwrap_err();
        assert!(
            only_revoked
                .message
                .contains("matches only keys already revoked")
        );
        assert_eq!(pick(&keys, "ck_Xx").unwrap().id, "7");
        let none = pick(&keys, "ck_Qq").unwrap_err();
        assert!(none.message.starts_with("No active key matches"));
    }
}
