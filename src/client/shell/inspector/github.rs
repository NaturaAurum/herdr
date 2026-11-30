//! Theme mapping and run drawing for native GitHub rows. Rows arrive already toned by the
//! provider; this only picks colors, so a theme change never needs a reload.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use unicode_segmentation::UnicodeSegmentation;

use super::*;
use crate::client::inspectors::Tone;

fn tone_style(tone: Tone, base: Style, palette: &Palette) -> Style {
    match tone {
        Tone::Plain => base,
        Tone::Dim => base.fg(palette.overlay0),
        Tone::Strong => base.add_modifier(Modifier::BOLD),
        Tone::Accent => base.fg(palette.accent),
        Tone::AccentStrong => base.fg(palette.accent).add_modifier(Modifier::BOLD),
        Tone::Good => base.fg(palette.green),
        Tone::Warn => base.fg(palette.yellow),
        Tone::Bad => base.fg(palette.red),
        Tone::Branch => base.fg(palette.mauve),
    }
}

/// Footer help for the keys `handle_inspector_key` honors in the GitHub section.
pub(super) const GH_HELP: &str = "j/k move · Enter open · r refresh · x close";

fn clip_end(text: &str, width: u16) -> usize {
    if display_width(text) <= width {
        return text.len();
    }
    let mut left = width.saturating_sub(1);
    for (offset, grapheme) in text.grapheme_indices(true) {
        let cells = display_width(grapheme);
        if cells > left {
            return offset;
        }
        left -= cells;
    }
    text.len()
}

pub(super) fn fit(text: &str, width: u16) -> Cow<'_, str> {
    let cut = clip_end(text, width);
    if cut == text.len() && !text.chars().any(char::is_control) {
        return Cow::Borrowed(text);
    }
    let mut out: String = text[..cut]
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    if cut < text.len() && width > 0 {
        out.push('…');
    }
    Cow::Owned(out)
}

/// Draws the row as one `put_text` call per toned run, clipped to `area` on a grapheme
/// boundary with a trailing ellipsis in the color of the run it cuts.
pub(super) fn draw(buffer: &mut Buffer, line: &Line, area: Rect, base: Style, palette: &Palette) {
    if area.width == 0 {
        return;
    }
    let text = line.text.as_str();
    let cut = clip_end(text, area.width);
    let (mut x, mut start, mut style) = (area.x, 0usize, base);
    for &(end, tone) in &line.runs {
        style = tone_style(tone, base, palette);
        let clipped = end > cut;
        let end = end.min(cut);
        if end > start {
            let part = &text[start..end];
            put_text(buffer, x, area.y, area.right() - x, part, style);
            x += display_width(part);
            start = end;
        }
        if clipped {
            break;
        }
    }
    if cut < text.len() {
        put_text(buffer, x, area.y, area.right() - x, "…", style);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_color_status_apart_from_title_and_clip_at_the_edge() {
        let palette = Palette::catppuccin();
        let base = Style::default().fg(palette.text);
        let line = Line::styled(
            &[
                ("✗", Tone::Bad),
                (" build", Tone::Plain),
                (" ✓", Tone::Good),
            ],
            None,
        );
        let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 1));
        draw(&mut buffer, &line, Rect::new(0, 0, 8, 1), base, &palette);
        assert_eq!(buffer[(0, 0)].symbol(), "✗");
        assert_eq!(buffer[(0, 0)].fg, palette.red);
        assert_eq!(buffer[(2, 0)].fg, palette.text);
        assert_eq!(buffer[(7, 0)].fg, palette.green);
        let mut narrow = Buffer::empty(Rect::new(0, 0, 4, 1));
        draw(&mut narrow, &line, Rect::new(0, 0, 4, 1), base, &palette);
        assert_eq!(narrow[(3, 0)].symbol(), "…");
        assert_eq!(
            narrow[(3, 0)].fg,
            palette.text,
            "ellipsis keeps the cut run's color"
        );
    }

    #[test]
    fn fit_never_splits_a_grapheme() {
        assert_eq!(
            fit("e\u{301}e\u{301}e\u{301}e\u{301}", 3),
            "e\u{301}e\u{301}…"
        );
        assert_eq!(fit("한글😀한", 5), "한글…");
        assert_eq!(fit("ab", 5), "ab");
        assert_eq!(fit("a\tb", 5), "a b");
    }
}
