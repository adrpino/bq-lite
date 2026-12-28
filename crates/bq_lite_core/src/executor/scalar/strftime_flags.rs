//! Flags, widths and `E`/`O` in `%` elements, such as `%-d`, `%6Y`, `%^b` and `%Ey`.

use chrono::NaiveDateTime;

use super::strftime::{write_element, FormatParts};

const MAX_WIDTH: usize = 1 << 20;
const DATE_ELEMENTS: &str = "aAbBCdDeFgGhjmuUVwWxyY";
const TIME_ELEMENTS: &str = "HIklMpPrRSTX";

/// An element with at least one flag, width or modifier.
pub(super) struct FlaggedElement<'a> {
    text: &'a str,
    pad: Option<char>,
    upper: bool,
    swap_case: bool,
    width: usize,
    /// The letter, or `None` when the text ends before it.
    letter: Option<char>,
}

impl<'a> FlaggedElement<'a> {
    /// Reads the element at the `%` of `text`. `None` when it has only a letter.
    pub(super) fn read(text: &'a str) -> Option<Self> {
        let mut element = Self {
            text: "",
            pad: None,
            upper: false,
            swap_case: false,
            width: 0,
            letter: None,
        };
        let mut chars = text.char_indices().skip(1).peekable();
        while let Some((_, flag)) = chars.next_if(|(_, c)| "-_0^#".contains(*c)) {
            match flag {
                '^' => element.upper = true,
                '#' => element.swap_case = true,
                _ => element.pad = Some(flag),
            }
        }
        while let Some((_, digit)) = chars.next_if(|(_, c)| c.is_ascii_digit()) {
            let digit = digit.to_digit(10).and_then(|d| usize::try_from(d).ok());
            element.width = (element.width * 10 + digit.unwrap_or(0)).min(MAX_WIDTH);
        }
        let modifier = chars.next_if(|(_, c)| matches!(c, 'E' | 'O'));
        element.letter = chars.peek().map(|(_, c)| *c);
        let end = chars.next().map_or(text.len(), |(at, c)| at + c.len_utf8());
        element.text = text.get(..end)?;
        let is_plain = modifier.is_none()
            && element.pad.is_none()
            && element.width == 0
            && !element.upper
            && !element.swap_case;
        (!is_plain).then_some(element)
    }

    pub(super) const fn len(&self) -> usize {
        self.text.len()
    }

    pub(super) fn write(&self, out: &mut String, local: NaiveDateTime, parts: FormatParts) {
        let Some(letter) = self.letter else {
            return self.write_text(out, self.text);
        };
        let has_letter = |letters: &str| letters.contains(letter);
        let is_supported = match letter {
            '%' | 'n' | 't' => true,
            'c' | 's' => parts.date && parts.time,
            // `%X` of a DATE is midnight, but only with a flag.
            'X' => parts.time || self.pad.is_some() || self.width > 0,
            'z' | 'Z' => parts.offset.is_some(),
            _ if has_letter(DATE_ELEMENTS) => parts.date,
            _ if has_letter(TIME_ELEMENTS) => parts.time,
            _ => return self.write_text(out, self.text),
        };
        if !is_supported {
            out.push_str(self.text);
            return;
        }
        match letter {
            'z' => return self.write_offset(out),
            // The flags print the zone and the offset of BigQuery's servers, not of the value.
            'Z' => return self.write_text(out, if parts.is_dst() { "PDT" } else { "PST" }),
            's' => {
                let hours = if parts.is_dst() { 7 } else { 8 };
                let seconds = local.and_utc().timestamp() + hours * 3600;
                return self.write_number(out, &seconds.to_string(), 1, ' ');
            }
            _ => {}
        }
        let mut plain = String::new();
        let all_parts = FormatParts {
            time: parts.time || letter == 'X',
            ..parts
        };
        write_element(&mut plain, &format!("%{letter}"), local, all_parts);
        let digits = match letter {
            'C' | 'G' | 'u' | 'w' | 'Y' => 1,
            'j' => 3,
            'd' | 'e' | 'g' | 'H' | 'I' | 'k' | 'l' | 'm' | 'M' | 'S' | 'U' | 'V' | 'W' | 'y' => 2,
            _ => return self.write_text(out, &plain),
        };
        let default_pad = if matches!(letter, 'e' | 'k' | 'l') {
            ' '
        } else {
            '0'
        };
        self.write_number(out, plain.trim(), digits, default_pad);
    }

    fn write_number(&self, out: &mut String, plain: &str, digits: usize, default_pad: char) {
        let (pad, width) = match self.pad {
            Some('-') => (' ', self.width),
            Some('_') => (' ', self.width.max(digits)),
            Some(_) => ('0', self.width.max(digits)),
            None => (default_pad, self.width.max(digits)),
        };
        let number = plain.trim_start_matches('0');
        let number = if number.is_empty() { "0" } else { number };
        pad_to(out, number, pad, width);
    }

    fn write_offset(&self, out: &mut String) {
        self.write_text(out, "+");
        self.write_number(out, "0", 4, '0');
    }

    fn write_text(&self, out: &mut String, text: &str) {
        let pad = if self.pad == Some('0') { '0' } else { ' ' };
        let is_name = matches!(self.letter, Some('a' | 'A' | 'b' | 'B' | 'h'));
        let is_lower = self.swap_case && matches!(self.letter, Some('p' | 'Z'));
        if is_lower {
            pad_to(out, &text.to_lowercase(), pad, self.width);
        } else if (self.upper && self.letter != Some('P')) || (self.swap_case && is_name) {
            pad_to(out, &text.to_uppercase(), pad, self.width);
        } else {
            pad_to(out, text, pad, self.width);
        }
    }
}

fn pad_to(out: &mut String, text: &str, pad: char, width: usize) {
    let missing = width.saturating_sub(text.chars().count());
    out.extend(std::iter::repeat_n(pad, missing));
    out.push_str(text);
}
