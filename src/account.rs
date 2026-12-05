//! `crawl account`: who the key belongs to, the credits, the limits, and where the key came from.

use serde_json::json;

use crate::auth::store::KeySource;
use crate::codes::Exit;
use crate::output;
use crate::report;
use crate::session::Session;
use crate::wire::Account;

pub async fn run(session: &Session) -> Exit {
    let action = "read your account";
    let (_, client, source) = match session.account_client() {
        Ok(found) => found,
        Err(problem) => return session.fail(None, action, &problem),
    };
    match client.account().await {
        Ok(account) => {
            print(session, &account, &source);
            Exit::Ok
        }
        Err(problem) => session.fail(None, action, &problem),
    }
}

fn print(session: &Session, account: &Account, source: &KeySource) {
    let from = match source {
        KeySource::Env => "env".to_owned(),
        KeySource::File(path) => path.display().to_string(),
    };
    if session.global.json {
        let mut value = serde_json::to_value(account).expect("an account always serializes");
        value["key_source"] = json!(from);
        output::json(&value);
        return;
    }
    let held = match account.credits.held {
        0 => String::new(),
        held => format!(" ({} held by requests running now)", report::grouped(held)),
    };
    let key = &account.key;
    let name = if key.name.is_empty() {
        String::new()
    } else {
        format!(" \"{}\"", key.name)
    };
    let from = match source {
        KeySource::Env => "the CRAWLAPI_API_KEY environment variable".to_owned(),
        KeySource::File(path) => path.display().to_string(),
    };
    output::answer(&format!(
        "{}\nCredits  {}{held}\nLimits   {} requests a minute · {} at once\nKey      {}…{name} ({})\nFrom     {from}\n",
        account.email,
        report::grouped(account.credits.balance),
        report::grouped(u64::from(account.limits.rate_limit_per_min)),
        account.limits.max_concurrency,
        key.prefix,
        key.scope,
    ));
}
