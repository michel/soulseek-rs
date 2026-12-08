//! The Results pane's filter: what `/` takes in the window.
//!
//! Plain words narrow the list the way they always did, by file name or
//! user. Terms with a key in front narrow it the way `search`'s flags do,
//! through the same [`Filter`], so `br>=320` here and `--min-bitrate 320` on
//! the command line keep exactly the same files:
//!
//! | Term                      | Same as                         |
//! | ------------------------- | ------------------------------- |
//! | `br>=320` or `br:320`     | `--min-bitrate 320`             |
//! | `is:lossless`             | `--lossless`                    |
//! | `is:free`                 | `--free-slots`                  |
//! | `ext:flac` (`ext:flac,mp3`) | `--extension flac` (repeatable) |
//! | `-live`                   | `--exclude live`                |
//! | `size>=20mb`, `size<=1gb` | `--min-size`, `--max-size`      |
//! | `sort:bitrate`            | `--sort bitrate`                |
//!
//! Sizes take `k`, `m` or `g` (with or without a trailing `b`) in the same
//! 1024-based units the pane shows sizes in. A term that is still being typed
//! (`br>=`, `ext:`, a lone `-`) or that does not parse is ignored, so the list
//! does not blank out halfway through a word.

use crate::cli::SortKey;
use crate::commands::transfer::{self, Facts, Filter};
use crate::models::FileDisplayData;

/// A parsed filter: the words to look for, the restrictions, and the order.
#[derive(Debug, Clone, Default)]
pub struct ResultQuery {
    /// Lowercased words that must each appear in the file name or the user.
    pub words: Vec<String>,
    pub filter: Filter,
    /// The order to show the kept rows in; `None` keeps arrival order.
    pub sort: Option<SortKey>,
}

impl ResultQuery {
    /// Read a filter as typed.
    #[must_use]
    pub fn parse(query: &str) -> Self {
        let mut parsed = Self::default();
        for term in query.split_whitespace() {
            parsed.take(&term.to_lowercase());
        }
        parsed
    }

    fn take(&mut self, term: &str) {
        if let Some(excluded) = term.strip_prefix('-') {
            if !excluded.is_empty() {
                self.filter.exclude.push(excluded.to_string());
            }
            return;
        }
        if let Some(value) =
            after_any(term, &["br>=", "br:", "bitrate>=", "bitrate:"])
        {
            if let Ok(kbps) = value.parse() {
                self.filter.min_bitrate = Some(kbps);
            }
            return;
        }
        if let Some(value) = after_any(term, &["size>=", "size>"]) {
            if let Some(bytes) = parse_size(value) {
                self.filter.min_size = Some(bytes);
            }
            return;
        }
        if let Some(value) = after_any(term, &["size<=", "size<"]) {
            if let Some(bytes) = parse_size(value) {
                self.filter.max_size = Some(bytes);
            }
            return;
        }
        if let Some(value) = after_any(term, &["ext:"]) {
            self.filter.extensions.extend(
                value
                    .split(',')
                    .map(|ext| ext.trim_start_matches('.'))
                    .filter(|ext| !ext.is_empty())
                    .map(String::from),
            );
            return;
        }
        if let Some(value) = after_any(term, &["is:"]) {
            match value {
                "lossless" => self.filter.lossless_only = true,
                "free" => self.filter.free_slots_only = true,
                _ => {}
            }
            return;
        }
        if let Some(value) = after_any(term, &["sort:"]) {
            self.sort = match value {
                "bitrate" | "br" => Some(SortKey::Bitrate),
                "size" => Some(SortKey::Size),
                "speed" => Some(SortKey::Speed),
                "best" => Some(SortKey::Best),
                _ => self.sort,
            };
            return;
        }
        self.words.push(term.to_string());
    }

    /// Whether a row passes: every word, and every restriction.
    #[must_use]
    pub fn keeps(&self, file: &FileDisplayData) -> bool {
        if !self.filter.keeps(facts(file)) {
            return false;
        }
        if self.words.is_empty() {
            return true;
        }
        let name = file.filename.to_lowercase();
        let user = file.username.to_lowercase();
        self.words.iter().all(|word| {
            name.contains(word.as_str()) || user.contains(word.as_str())
        })
    }

    /// The rows that pass, in the asked-for order, beside their indices in
    /// `items` so a row on screen maps back to the unfiltered list.
    #[must_use]
    pub fn apply(
        &self,
        items: &[FileDisplayData],
    ) -> (Vec<FileDisplayData>, Vec<usize>) {
        let mut indices: Vec<usize> = items
            .iter()
            .enumerate()
            .filter(|(_, file)| self.keeps(file))
            .map(|(idx, _)| idx)
            .collect();
        if let Some(sort) = self.sort {
            indices.sort_by(|&a, &b| {
                transfer::compare(sort, facts(&items[a]), facts(&items[b]))
            });
        }
        let kept = indices.iter().map(|&idx| items[idx].clone()).collect();
        (kept, indices)
    }
}

fn facts(file: &FileDisplayData) -> Facts<'_> {
    Facts {
        user: &file.username,
        path: &file.filename,
        size: file.size,
        bitrate: file.bitrate,
        lossless: file.lossless,
        free_slot: file.slots > 0,
        speed: file.speed,
    }
}

/// What follows the first of `keys` that `term` starts with.
fn after_any<'a>(term: &'a str, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| term.strip_prefix(key))
}

/// `20mb`, `1.5g`, `700k`, `4096`: bytes, in the pane's 1024-based units.
fn parse_size(value: &str) -> Option<u64> {
    let value = value.strip_suffix('b').unwrap_or(value);
    let (number, unit) = match value.char_indices().last()? {
        (at, 'k') => (&value[..at], 1u64 << 10),
        (at, 'm') => (&value[..at], 1 << 20),
        (at, 'g') => (&value[..at], 1 << 30),
        _ => (value, 1),
    };
    let number: f64 = number.parse().ok()?;
    if !number.is_finite() || number < 0.0 {
        return None;
    }
    Some((number * unit as f64) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(
        name: &str,
        user: &str,
        bitrate: Option<u32>,
        lossless: bool,
    ) -> FileDisplayData {
        FileDisplayData {
            filename: name.to_string(),
            username: user.to_string(),
            size: 5 << 20,
            slots: 1,
            bitrate,
            lossless,
            ..Default::default()
        }
    }

    fn names(query: &str, items: &[FileDisplayData]) -> Vec<String> {
        let (kept, _) = ResultQuery::parse(query).apply(items);
        kept.into_iter().map(|file| file.filename).collect()
    }

    fn sample() -> Vec<FileDisplayData> {
        vec![
            row("@@a\\low.mp3", "alice", Some(128), false),
            row("@@a\\album.flac", "alice", None, true),
            row("@@b\\high.mp3", "bob", Some(320), false),
            row("@@b\\live\\unknown.ogg", "bob", None, false),
        ]
    }

    #[test]
    fn plain_words_must_all_match_the_name_or_the_user() {
        assert_eq!(
            names("ALICE", &sample()),
            ["@@a\\low.mp3", "@@a\\album.flac"]
        );
        assert_eq!(names("bob mp3", &sample()), ["@@b\\high.mp3"]);
        assert!(names("alice ogg", &sample()).is_empty());
    }

    #[test]
    fn a_bitrate_floor_keeps_lossless_and_lossy_files_above_it() {
        let expected = ["@@a\\album.flac", "@@b\\high.mp3"];
        assert_eq!(names("br>=320", &sample()), expected);
        assert_eq!(names("br:320", &sample()), expected);
        assert_eq!(names("bitrate>=320", &sample()), expected);
    }

    #[test]
    fn is_terms_match_the_cli_flags() {
        assert_eq!(names("is:lossless", &sample()), ["@@a\\album.flac"]);
        let mut busy = sample();
        busy[0].slots = 0;
        assert_eq!(names("is:free alice", &busy), ["@@a\\album.flac"]);
    }

    #[test]
    fn ext_and_exclude_terms_narrow_by_path() {
        assert_eq!(
            names("ext:.MP3", &sample()),
            ["@@a\\low.mp3", "@@b\\high.mp3"]
        );
        assert_eq!(
            names("ext:flac,ogg", &sample()),
            ["@@a\\album.flac", "@@b\\live\\unknown.ogg"]
        );
        assert_eq!(names("bob -live", &sample()), ["@@b\\high.mp3"]);
    }

    #[test]
    fn size_terms_read_the_units_the_pane_shows() {
        let mut items = sample();
        items[0].size = 3 << 20;
        items[2].size = 30 << 20;
        assert_eq!(names("size>=20mb", &items), ["@@b\\high.mp3"]);
        assert_eq!(names("size<4m", &items), ["@@a\\low.mp3"]);
        assert_eq!(parse_size("1.5k"), Some(1536));
        assert_eq!(parse_size("4096"), Some(4096));
        assert_eq!(parse_size("1g"), Some(1 << 30));
        assert_eq!(parse_size("lots"), None);
    }

    #[test]
    fn sort_bitrate_puts_lossless_first_then_the_highest_bitrate() {
        let (kept, indices) =
            ResultQuery::parse("sort:bitrate").apply(&sample());
        let order: Vec<&str> =
            kept.iter().map(|file| file.filename.as_str()).collect();
        assert_eq!(
            order,
            [
                "@@a\\album.flac",
                "@@b\\high.mp3",
                "@@a\\low.mp3",
                "@@b\\live\\unknown.ogg"
            ]
        );
        assert_eq!(indices, [1, 2, 0, 3], "rows still map to the originals");
    }

    #[test]
    fn terms_still_being_typed_filter_nothing() {
        for partial in ["br>=", "br>=3x", "ext:", "-", "size>=", "is:", "sort:"]
        {
            assert_eq!(names(partial, &sample()).len(), 4, "{partial}");
        }
    }

    #[test]
    fn terms_combine_with_each_other_and_with_words() {
        assert_eq!(
            names("alice br>=320 ext:flac sort:size", &sample()),
            ["@@a\\album.flac"]
        );
    }

    #[test]
    fn an_empty_query_keeps_everything_in_arrival_order() {
        let (kept, indices) = ResultQuery::parse("  ").apply(&sample());
        assert_eq!(kept.len(), 4);
        assert_eq!(indices, [0, 1, 2, 3]);
    }
}
