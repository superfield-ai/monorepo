//! Itemization: split one line of text into runs that share a bidirectional level and a script.
//!
//! Each run is shaped on its own, with its own direction and script, and the runs are placed in
//! visual order. Levels come from the Unicode Bidirectional Algorithm (`unicode-bidi`, bought,
//! see "Font dependencies" in `wham/ARCHITECTURE.md`). Scripts come from HarfRust's own script
//! table.

use std::ops::Range;

use harfrust::Script;

/// One run of text that shares a bidirectional level and a script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// Byte range of the run in the line's text.
    pub range: Range<usize>,
    /// Bidirectional embedding level. Odd levels read right to left.
    pub level: u8,
    /// The run's script. `None` when the whole run is common characters such as digits or
    /// punctuation with no letters around them.
    pub script: Option<Script>,
}

impl Item {
    pub fn rtl(&self) -> bool {
        self.level % 2 == 1
    }
}

/// The script of each character, with common and inherited characters taking the script of the
/// letter before them (or, at the start of a run, the first letter after).
fn scripts(text: &str, run: Range<usize>) -> Vec<(usize, Option<Script>)> {
    let mut buffer = harfrust::Buffer::new();
    let mut out: Vec<(usize, Option<Script>)> = Vec::new();
    for (at, ch) in text[run.clone()].char_indices() {
        buffer.clear();
        buffer.push(ch as u32, 0);
        buffer.guess_segment_properties();
        out.push((run.start + at, buffer.script()));
    }
    let mut last = None;
    for (_, s) in out.iter_mut() {
        match s {
            Some(_) => last = *s,
            None => *s = last,
        }
    }
    let first = out.iter().find_map(|(_, s)| *s);
    for (_, s) in out.iter_mut() {
        if s.is_none() {
            *s = first;
        } else {
            break;
        }
    }
    out
}

/// Split `text` into runs, in visual order (left to right on screen). Within a right-to-left
/// level run the script runs come in reverse logical order. ASCII text is one left-to-right
/// Latin run, which skips the algorithm.
pub fn itemize(text: &str) -> Vec<Item> {
    if text.is_empty() {
        return Vec::new();
    }
    if text.is_ascii() {
        return vec![Item {
            range: 0..text.len(),
            level: 0,
            script: Some(Script::LATIN),
        }];
    }
    let info = unicode_bidi::BidiInfo::new(text, None);
    let mut items = Vec::new();
    for para in &info.paragraphs {
        let (levels, runs) = info.visual_runs(para, para.range.clone());
        for run in runs {
            let level = levels[run.start].number();
            let chars = scripts(text, run.clone());
            let mut group: Vec<Item> = Vec::new();
            for (i, &(at, script)) in chars.iter().enumerate() {
                let end = chars.get(i + 1).map_or(run.end, |c| c.0);
                match group.last_mut() {
                    Some(g) if g.script == script => g.range.end = end,
                    _ => group.push(Item {
                        range: at..end,
                        level,
                        script,
                    }),
                }
            }
            if level % 2 == 1 {
                group.reverse();
            }
            items.extend(group);
        }
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALEF: char = '\u{5d0}';
    const BET: char = '\u{5d1}';

    #[test]
    fn ascii_is_one_left_to_right_run() {
        let items = itemize("Hello, world");
        assert_eq!(items.len(), 1);
        assert!(!items[0].rtl());
        assert_eq!(items[0].range, 0..12);
    }

    #[test]
    fn hebrew_inside_latin_is_its_own_right_to_left_run() {
        let text = format!("AB {ALEF}{BET} AB");
        let items = itemize(&text);
        let rtl: Vec<bool> = items.iter().map(Item::rtl).collect();
        assert!(rtl.contains(&true) && rtl.contains(&false), "{items:?}");
        let hebrew = items.iter().find(|i| i.rtl()).unwrap();
        assert_eq!(&text[hebrew.range.clone()], format!("{ALEF}{BET}"));
        assert_eq!(hebrew.script, Some(Script::HEBREW));
    }

    #[test]
    fn scripts_split_a_run_and_common_characters_join_the_letter_before() {
        let text = "AB \u{3b1}\u{3b2}";
        let items = itemize(text);
        assert_eq!(items.len(), 2, "{items:?}");
        assert_eq!(items[0].script, Some(Script::LATIN));
        assert_eq!(&text[items[0].range.clone()], "AB ");
        assert_eq!(items[1].script, Some(Script::GREEK));
    }

    #[test]
    fn a_right_to_left_paragraph_puts_its_latin_run_on_the_left() {
        let text = format!("{ALEF}{BET} AB");
        let items = itemize(&text);
        let first = &items[0];
        assert_eq!(&text[first.range.clone()], "AB");
        assert!(items.last().unwrap().rtl());
    }
}
