//! Aligned columns on stdout for the account commands: plain text, no colour, so a pipe gets
//! the same table a person sees.

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Right,
}

pub fn render(columns: &[(&str, Align)], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = columns
        .iter()
        .map(|(name, _)| display_width(name))
        .collect();
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(display_width(cell));
        }
    }
    let line = |cells: Vec<&str>| {
        let mut text = String::new();
        for (index, ((cell, width), (_, align))) in
            cells.iter().zip(&widths).zip(columns).enumerate()
        {
            if index > 0 {
                text.push_str("  ");
            }
            let pad = " ".repeat(width - display_width(cell));
            match align {
                Align::Left => {
                    text.push_str(cell);
                    text.push_str(&pad);
                }
                Align::Right => {
                    text.push_str(&pad);
                    text.push_str(cell);
                }
            }
        }
        text.trim_end().to_owned() + "\n"
    };
    let mut out = line(columns.iter().map(|(name, _)| *name).collect());
    for row in rows {
        out.push_str(&line(row.iter().map(String::as_str).collect()));
    }
    out
}

/// The columns a terminal gives `text`: East Asian wide characters and emoji take two, marks
/// that combine with the character before them none. VS16 shows the character before it as a
/// two-column emoji, and a zero-width joiner folds the pictograph after it into the one before.
fn display_width(text: &str) -> usize {
    let (mut width, mut last, mut joined) = (0, 0, false);
    for ch in text.chars() {
        let code = u32::from(ch);
        if code == 0x200D {
            joined = true;
            continue;
        }
        if code == 0xFE0F {
            if last == 1 {
                width += 1;
                last = 2;
            }
            continue;
        }
        let own = char_width(code);
        if own == 0 {
            continue;
        }
        let folded = joined && (own == 2 || matches!(code, 0x2600..=0x27BF | 0x2B00..=0x2BFF));
        joined = false;
        last = if folded { 0 } else { own };
        width += last;
    }
    width
}

fn char_width(code: u32) -> usize {
    match code {
        0x0300..=0x036F
        | 0x0483..=0x0489
        | 0x0591..=0x05BD
        | 0x0610..=0x061A
        | 0x064B..=0x065F
        | 0x0670
        | 0x06D6..=0x06DC
        | 0x0900..=0x0902
        | 0x093A
        | 0x093C
        | 0x0941..=0x0948
        | 0x094D
        | 0x0951..=0x0957
        | 0x0962..=0x0963
        | 0x1AB0..=0x1AFF
        | 0x1DC0..=0x1DFF
        | 0x200B..=0x200F
        | 0x2060..=0x2064
        | 0x20D0..=0x20FF
        | 0xFE00..=0xFE0F
        | 0xFE20..=0xFE2F
        | 0x1F3FB..=0x1F3FF
        | 0xE0020..=0xE007F
        | 0xE0100..=0xE01EF => 0,
        0x1100..=0x115F
        | 0x231A..=0x231B
        | 0x23E9..=0x23F3
        | 0x23F8..=0x23FA
        | 0x25FD..=0x25FE
        | 0x2614..=0x2615
        | 0x2648..=0x2653
        | 0x267F
        | 0x2693
        | 0x26A1
        | 0x26AA..=0x26AB
        | 0x26BD..=0x26BE
        | 0x26C4..=0x26C5
        | 0x26CE
        | 0x26D4
        | 0x26EA
        | 0x26F2..=0x26F3
        | 0x26F5
        | 0x26FA
        | 0x26FD
        | 0x2705
        | 0x270A..=0x270B
        | 0x2728
        | 0x274C
        | 0x274E
        | 0x2753..=0x2755
        | 0x2757
        | 0x2795..=0x2797
        | 0x27B0
        | 0x27BF
        | 0x2B1B..=0x2B1C
        | 0x2B50
        | 0x2B55
        | 0x2E80..=0x303E
        | 0x3041..=0x33FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xA000..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE4F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x1F004
        | 0x1F0CF
        | 0x1F18E
        | 0x1F191..=0x1F19A
        | 0x1F200..=0x1F2FF
        | 0x1F300..=0x1F3FA
        | 0x1F400..=0x1F64F
        | 0x1F680..=0x1F6FF
        | 0x1F900..=0x1F9FF
        | 0x1FA70..=0x1FAFF
        | 0x20000..=0x3FFFD => 2,
        _ => 1,
    }
}

pub fn print(columns: &[(&str, Align)], rows: &[Vec<String>]) {
    crate::output::answer(&render(columns, rows));
}

/// `2026-02-01T10:00:00.000Z` → `2026-02-01 10:00` (UTC).
pub fn when(timestamp: &str) -> String {
    timestamp.get(..16).unwrap_or(timestamp).replace('T', " ")
}

pub fn money(cents: u64, currency: &str) -> String {
    let amount = format!("{}.{:02}", cents / 100, cents % 100);
    if currency.eq_ignore_ascii_case("usd") {
        format!("${amount}")
    } else {
        format!("{amount} {}", currency.to_ascii_uppercase())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_line_up_and_numbers_sit_right() {
        let table = render(
            &[("NAME", Align::Left), ("CREDITS", Align::Right)],
            &[
                vec!["Starter".into(), "10,000".into()],
                vec!["Scale".into(), "5".into()],
            ],
        );

        assert_eq!(
            table,
            "NAME     CREDITS\nStarter   10,000\nScale          5\n"
        );
    }

    #[test]
    fn wide_characters_and_emoji_keep_the_next_column_in_line() {
        let names = [
            "🚀日本語キー🔑",
            "ci",
            "✅ prod",
            "⭐ key",
            "☕",
            "🈁",
            "❤️",
            "👨‍👩‍👧",
            "हिन्दी",
            "★ …•",
        ];
        let rows: Vec<Vec<String>> = names
            .iter()
            .map(|name| vec![(*name).to_owned(), "cli".to_owned()])
            .collect();

        let table = render(&[("NAME", Align::Left), ("SCOPE", Align::Left)], &rows);

        let starts: Vec<usize> = table
            .lines()
            .map(|line| display_width(&line[..line.rfind("  ").unwrap() + 2]))
            .collect();
        assert_eq!(starts, [16; 11], "{table}");
        let widths: Vec<usize> = names.iter().map(|name| display_width(name)).collect();
        assert_eq!(widths, [14, 2, 7, 6, 2, 2, 2, 2, 5, 4]);
        assert_eq!(display_width("👨‍👩‍👧‍👦"), 2);
        assert_eq!(display_width("🏃‍♀️"), 2);
        assert_eq!(display_width("🇯🇵"), 2);
        assert_eq!(display_width("🇺🇸 us"), 5);
        assert_eq!(display_width("🅰"), 1);
        assert_eq!(display_width("🄰"), 1);
        assert_eq!(display_width("🀄🆎"), 4);
        assert_eq!(display_width("★"), 1);
        assert_eq!(display_width("★\u{fe0f}"), 2);
        assert_eq!(display_width("e\u{301}"), 1);
    }

    #[test]
    fn times_and_money_read_plainly() {
        assert_eq!(when("2026-02-01T10:00:00.000Z"), "2026-02-01 10:00");
        assert_eq!(money(1000, "usd"), "$10.00");
        assert_eq!(money(4999, "eur"), "49.99 EUR");
    }
}
