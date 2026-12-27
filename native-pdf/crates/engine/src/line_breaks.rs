//! Where a line may end inside a word, without a dictionary: after a compound's own hyphen or dash, between
//! Chinese and Japanese characters, and where the writer or the page already split the word (a soft hyphen or a
//! hyphen at the end of a row), which is remembered as a digest so that no text is stored.
use std::collections::BTreeSet;

pub(crate) const SHY: char = '\u{ad}';
/// Characters no row may begin with, and none may end with.
const NO_START: &str = "）］｝〉》」』】〕〗”’)]}、。，．・：；？！,.:;?!%％‥…ぁぃぅぇぉっゃゅょゎァィゥェォッャュョヮヵヶーゝゞヽヾ々";
const NO_END: &str = "（［｛〈《「『【〔〖“‘([{";

pub(crate) fn no_break_space(c: char) -> bool {
    matches!(c, '\u{a0}' | '\u{202f}' | '\u{2007}')
}
/// Kana, Han and their punctuation and fullwidth forms. Hangul parts at spaces and is left out, as are Bopomofo,
/// Yi and the scripts that need a dictionary (Thai, Lao, Khmer).
pub(crate) fn cjk(c: char) -> bool {
    matches!(c, '\u{3000}'..='\u{30ff}' | '\u{31f0}'..='\u{31ff}' | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}'
        | '\u{f900}'..='\u{faff}' | '\u{ff00}'..='\u{ff9f}' | '\u{20000}'..='\u{3ffff}')
}
/// The marks that continue a grapheme cluster in Latin and Japanese text; not the whole of UAX 29.
fn extends(c: char) -> bool {
    matches!(c, '\u{300}'..='\u{36f}' | '\u{200d}' | '\u{3099}' | '\u{309a}' | '\u{ff9e}' | '\u{ff9f}'
        | '\u{fe00}'..='\u{fe0f}' | '\u{e0100}'..='\u{e01ef}')
}
fn key(a: &str, mark: char, b: &str) -> String {
    let mut digest = crate::verify::digest(format!("{a}{mark}{b}").as_bytes());
    digest.truncate(16);
    digest
}
/// A word the writer or the page splits between `a` and `b`.
pub(crate) fn split_key(a: &str, b: &str) -> String {
    let edge = |c: char| !c.is_alphanumeric();
    key(a.trim_start_matches(edge), SHY, b.trim_end_matches(edge))
}
/// Two words joined by a no-break space.
pub(crate) fn tie_key(a: &str, b: &str) -> String {
    key(a, '\u{a0}', b)
}
/// What a text says about its own breaks: the places of its soft hyphens and no-break spaces.
pub(crate) fn hints(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for chunk in text.split(|c: char| c.is_whitespace() && !no_break_space(c)) {
        let mut before: Option<String> = None;
        for word in chunk.split(no_break_space).filter(|w| !w.is_empty()) {
            let clean = word.replace(SHY, "");
            for (at, _) in word.match_indices(SHY) {
                let cut = word[..at].replace(SHY, "").len();
                out.insert(split_key(&clean[..cut], &clean[cut..]));
            }
            if let Some(a) = &before {
                out.insert(tie_key(a, &clean));
            }
            before = Some(clean);
        }
    }
    out
}
/// The places inside `word` where a row may end, as (characters before it, whether a hyphen has to be drawn).
pub(crate) fn opportunities(word: &str, known: &BTreeSet<String>) -> Vec<(usize, bool)> {
    let chars = word.char_indices().collect::<Vec<_>>();
    let at = |i: usize| chars.get(i).map(|c| c.1);
    let letter = |i: usize| at(i).is_some_and(char::is_alphabetic);
    let mut out = vec![];
    for k in 1..chars.len() {
        let (byte, n) = chars[k];
        let p = chars[k - 1].1;
        let held = |c: char| no_break_space(c) || matches!(c, '\u{2011}' | '\u{2060}' | '\u{feff}');
        if extends(n) || p == '\u{200d}' || held(p) || held(n) {
            continue;
        }
        let own = match p {
            '-' | '\u{2010}' => k >= 3 && letter(k - 3) && letter(k - 2) && letter(k) && letter(k + 1),
            // A range of numbers stays on one row.
            '\u{2013}' | '\u{2014}' => k >= 2 && at(k - 2).is_some_and(char::is_alphanumeric) && n.is_alphanumeric()
                && !(at(k - 2).is_some_and(char::is_numeric) && n.is_numeric()),
            _ => false,
        };
        if own || (cjk(p) || cjk(n)) && !NO_END.contains(p) && !NO_START.contains(n) {
            out.push((k, false));
        } else if letter(k - 1) && letter(k) && !known.is_empty() && known.contains(&split_key(&word[..byte], &word[byte..])) {
            out.push((k, true));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn places(word: &str, told: &str) -> Vec<(usize, bool)> {
        opportunities(word, &hints(told))
    }

    #[test]
    fn a_compound_parts_after_its_own_hyphen_or_dash() {
        assert_eq!(places("credit-default", ""), [(7, false)]);
        assert_eq!(places("Donau-Dampfschiff", ""), [(6, false)]);
        assert_eq!(places("Ankara\u{2014}İstanbul", ""), [(7, false)]);
        for whole in ["e-mail", "1873-1875", "1873\u{2013}1875", "-5", "non\u{2011}breaking", "1.234,56"] {
            assert_eq!(places(whole, ""), [], "{whole}");
        }
    }

    #[test]
    fn a_word_parts_only_where_its_writer_or_page_split_it() {
        assert_eq!(places("değerlendirme", ""), []);
        assert_eq!(places("değerlendirme,", "de\u{ad}ğerlen\u{ad}dirme"), [(2, true), (8, true)]);
        assert_eq!(places("(collateral)", "col\u{ad}lateral"), [(4, true)]);
        assert_eq!(places("Versicherungsgesellschaft", "Versicherungs\u{ad}gesellschaft"), [(13, true)]);
        // Never inside a number or a grapheme cluster.
        assert_eq!(places("1234", "12\u{ad}34"), []);
        assert_eq!(places("cafe\u{301}", "cafe\u{ad}\u{301}"), []);
    }

    #[test]
    fn japanese_and_chinese_part_between_characters_but_not_at_their_punctuation() {
        // No row begins with a closing mark or a small kana, none ends with an opening one.
        assert_eq!(places("漢字「かな」。", ""), [(1, false), (2, false), (4, false)]);
        assert_eq!(places("ちょっと", ""), [(3, false)]);
        assert_eq!(places("漢\u{2060}字", ""), []);
    }

    #[test]
    fn a_no_break_space_is_remembered_as_a_tie() {
        let told = hints("up 12\u{a0}% in §\u{202f}5 now");
        assert!(told.contains(&tie_key("12", "%")) && told.contains(&tie_key("§", "5")));
        assert_eq!(told.len(), 2);
    }
}
