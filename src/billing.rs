//! `crawl billing packs | purchases | auto-top-up | buy`: the account's money, read through
//! the app; buying opens Stripe's own checkout page.

use reqwest::Method;

use crate::api::{self, Client};
use crate::app::{self, body, call, show};
use crate::args::BillingCommand;
use crate::codes::Exit;
use crate::output;
use crate::problem::Problem;
use crate::report::grouped;
use crate::session::Session;
use crate::table::{self, Align, money};
use crate::wire::{AutoTopUp, Checkout, CheckoutRequest, Packs, Purchase, Purchases};

pub async fn run(session: &Session, command: &BillingCommand) -> Exit {
    let action = match command {
        BillingCommand::Packs => "list the packs",
        BillingCommand::Purchases => "list your purchases",
        BillingCommand::AutoTopUp => "read your auto top-up",
        BillingCommand::Buy { .. } => "open a checkout",
    };
    let result = async {
        let (_, client, _) = session.account_client()?;
        match command {
            BillingCommand::Packs => packs(session, &client).await,
            BillingCommand::Purchases => purchases(session, &client).await,
            BillingCommand::AutoTopUp => auto_top_up(session, &client).await,
            BillingCommand::Buy {
                pack_id,
                no_browser,
            } => buy(session, &client, pack_id, *no_browser).await,
        }
    }
    .await;
    app::finish(session, action, result)
}

async fn packs(session: &Session, client: &Client) -> Result<(), Problem> {
    let value = call(client, Method::GET, "/billing/packs", None, api::READ).await?;
    show(session, value, |packs: Packs| {
        let rows: Vec<Vec<String>> = packs
            .packs
            .iter()
            .map(|pack| {
                vec![
                    if pack.featured {
                        format!("{} ★", pack.id)
                    } else {
                        pack.id.clone()
                    },
                    pack.name.clone(),
                    money(pack.price_cents, &pack.currency),
                    grouped(pack.credits),
                    grouped(u64::from(pack.rate_limit_per_min)),
                    pack.max_concurrency.to_string(),
                ]
            })
            .collect();
        table::print(
            &[
                ("ID", Align::Left),
                ("NAME", Align::Left),
                ("PRICE", Align::Right),
                ("CREDITS", Align::Right),
                ("RATE/MIN", Align::Right),
                ("CONCURRENCY", Align::Right),
            ],
            &rows,
        );
    })
}

async fn purchases(session: &Session, client: &Client) -> Result<(), Problem> {
    let value = call(client, Method::GET, "/billing/purchases", None, api::READ).await?;
    show(session, value, |purchases: Purchases| {
        output::answer(&purchase_table(&purchases.purchases));
    })
}

/// The purchases as a table, with a DISPUTED column whenever a dispute took credits back.
fn purchase_table(purchases: &[Purchase]) -> String {
    if purchases.is_empty() {
        return "No purchases yet.\n".to_owned();
    }
    let disputed = purchases
        .iter()
        .any(|purchase| purchase.disputed_credits > 0);
    let rows: Vec<Vec<String>> = purchases
        .iter()
        .map(|purchase| {
            let mut row = vec![
                table::when(&purchase.created_at),
                purchase.pack_id.clone(),
                purchase.status.replace('_', " "),
                money(purchase.price_cents, &purchase.currency),
                grouped(purchase.credits),
                grouped(purchase.refunded_credits),
            ];
            if disputed {
                row.push(grouped(purchase.disputed_credits));
            }
            row.push(purchase.id.clone());
            row
        })
        .collect();
    let mut columns = vec![
        ("DATE (UTC)", Align::Left),
        ("PACK", Align::Left),
        ("STATUS", Align::Left),
        ("PRICE", Align::Right),
        ("CREDITS", Align::Right),
        ("REFUNDED", Align::Right),
    ];
    if disputed {
        columns.push(("DISPUTED", Align::Right));
    }
    columns.push(("ID", Align::Left));
    table::render(&columns, &rows)
}

async fn auto_top_up(session: &Session, client: &Client) -> Result<(), Problem> {
    let value = call(client, Method::GET, "/billing/auto-top-up", None, api::READ).await?;
    show(session, value, |state: AutoTopUp| {
        output::answer(&describe(&state))
    })
}

fn describe(state: &AutoTopUp) -> String {
    let mut lines = vec![format!(
        "Auto top-up  {}",
        if state.enabled { "on" } else { "off" }
    )];
    if let Some(pack) = &state.pack_id {
        lines.push(format!("Pack         {pack}"));
    }
    if let Some(threshold) = state.threshold_credits {
        lines.push(format!("When below   {} credits", grouped(threshold)));
    }
    if let Some(cap) = state.monthly_cap_cents {
        lines.push(format!(
            "Monthly cap  {} ({} spent this month)",
            money(cap, "usd"),
            money(state.spent_cents, "usd")
        ));
    }
    let card = state.card.as_ref().map(|card| {
        format!(
            "{} ••{}",
            card.brand.as_deref().unwrap_or("card"),
            card.last4.as_deref().unwrap_or("????")
        )
    });
    lines.push(format!(
        "Card         {}",
        card.as_deref().unwrap_or("none saved")
    ));
    if let Some(stopped) = &state.stopped {
        lines.push(format!("Stopped      {}", stopped.replace('_', " ")));
    }
    lines.join("\n") + "\n"
}

async fn buy(
    session: &Session,
    client: &Client,
    pack_id: &str,
    no_browser: bool,
) -> Result<(), Problem> {
    let request = CheckoutRequest { pack_id };
    let value = call(
        client,
        Method::POST,
        "/billing/checkout",
        body(&request),
        api::ONCE,
    )
    .await?;
    show(session, value, |checkout: Checkout| {
        output::answer_line(&checkout.url);
        if session.may_open_browser(no_browser) && open::that_detached(&checkout.url).is_ok() {
            output::note(output::OK, "✓", "Opened Stripe's checkout in your browser.");
        } else {
            output::note(
                output::OK,
                "→",
                "Open the link above to pay on Stripe's checkout page.",
            );
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::Card;

    fn purchase(status: &str, refunded: u64, disputed: u64) -> Purchase {
        Purchase {
            id: "55555555-5555-5555-5555-555555555555".into(),
            pack_id: "builder".into(),
            status: status.into(),
            price_cents: 4_900,
            currency: "usd".into(),
            credits: 70_000,
            refunded_credits: refunded,
            disputed_credits: disputed,
            created_at: "2026-11-01T10:00:00.000Z".into(),
        }
    }

    #[test]
    fn no_purchase_says_so_and_a_dispute_is_never_hidden() {
        let plain = purchase_table(&[purchase("partially_refunded", 500, 0)]);
        let disputed =
            purchase_table(&[purchase("dispute_lost", 0, 15_000), purchase("paid", 0, 0)]);

        assert_eq!(purchase_table(&[]), "No purchases yet.\n");
        assert!(!plain.contains("DISPUTED"), "{plain}");
        let lines: Vec<&str> = disputed.lines().collect();
        assert!(lines[0].contains("REFUNDED  DISPUTED  ID"), "{disputed}");
        assert!(
            lines[1].contains("dispute lost") && lines[1].contains("  0    15,000  "),
            "{disputed}"
        );
        assert!(lines[2].contains("  0         0  "), "{disputed}");
    }

    #[test]
    fn an_auto_top_up_reads_as_a_short_summary() {
        let state = AutoTopUp {
            enabled: true,
            pack_id: Some("builder".into()),
            threshold_credits: Some(1_000),
            monthly_cap_cents: Some(10_000),
            stopped: Some("card_declined".into()),
            card: Some(Card {
                brand: Some("visa".into()),
                last4: Some("4242".into()),
            }),
            spent_cents: 2_000,
        };

        assert_eq!(
            describe(&state),
            "Auto top-up  on\nPack         builder\nWhen below   1,000 credits\nMonthly cap  $100.00 ($20.00 spent this month)\nCard         visa ••4242\nStopped      card declined\n"
        );
    }
}
