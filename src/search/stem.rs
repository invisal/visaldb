//! The stemmer of Snowball for English, also called Porter2, which PostgreSQL uses for its
//! `english` configuration. It cuts endings, so that "running" and "runs" are both "run".
//! What is left need not be a word: "ponies" becomes "poni".
//!
//! The steps and their names are those of the definition at snowballstem.org.

const DOUBLES: [&str; 9] = ["bb", "dd", "ff", "gg", "mm", "nn", "pp", "rr", "tt"];

/// Words that become another word.
const SPECIAL: [(&str, &str); 11] = [
    ("skis", "ski"),
    ("skies", "sky"),
    ("dying", "die"),
    ("lying", "lie"),
    ("tying", "tie"),
    ("idly", "idl"),
    ("gently", "gentl"),
    ("ugly", "ugli"),
    ("early", "earli"),
    ("only", "onli"),
    ("singly", "singl"),
];

/// Words that stay as they are.
const KEPT: [&str; 7] = ["sky", "news", "howe", "atlas", "cosmos", "bias", "andes"];

/// The same, but only after step 1a.
const KEPT_LATER: [&str; 8] = [
    "inning", "outing", "canning", "herring", "earring", "proceed", "exceed", "succeed",
];

/// Returns the stem of a word, which must be in lower case.
pub fn stem(word: &str) -> String {
    if word.chars().count() <= 2 {
        return word.to_owned();
    }
    let word = word.strip_prefix('\'').unwrap_or(word);
    if let Some((_, to)) = SPECIAL.iter().find(|(from, _)| *from == word) {
        return (*to).to_owned();
    }
    if KEPT.contains(&word) {
        return word.to_owned();
    }
    let mut stemmer = Stemmer::new(word);
    stemmer.step_0();
    stemmer.step_1a();
    if !KEPT_LATER.contains(&stemmer.text().as_str()) {
        stemmer.step_1b();
        stemmer.step_1c();
        stemmer.step_2();
        stemmer.step_3();
        stemmer.step_4();
        stemmer.step_5();
    }
    stemmer.text().to_lowercase()
}

struct Stemmer {
    /// A `Y` is a "y" that is not a vowel.
    word: Vec<char>,
    /// Where the regions R1 and R2 start. Endings are only cut inside of them, so that
    /// short words keep theirs. They stay where they are when the word gets shorter, and
    /// can then be after its end.
    r1: usize,
    r2: usize,
}

fn is_vowel(letter: char) -> bool {
    matches!(letter, 'a' | 'e' | 'i' | 'o' | 'u' | 'y')
}

impl Stemmer {
    fn new(word: &str) -> Self {
        let mut word: Vec<char> = word.chars().collect();
        for position in 0..word.len() {
            let after_vowel = position > 0 && is_vowel(word[position - 1]);
            if word[position] == 'y' && (position == 0 || after_vowel) {
                word[position] = 'Y';
            }
        }
        let text: String = word.iter().collect();
        let starts = ["gener", "commun", "arsen"];
        let start = starts.iter().find(|start| text.starts_with(**start));
        let r1 = match start {
            Some(start) => start.len(),
            None => region(&word, 0),
        };
        let r2 = region(&word, r1);
        Self { word, r1, r2 }
    }

    fn text(&self) -> String {
        self.word.iter().collect()
    }

    fn ends_with(&self, ending: &str) -> bool {
        let ending = ending.chars();
        let count = ending.clone().count();
        self.word.len() >= count
            && self.word[self.word.len() - count..]
                .iter()
                .copied()
                .eq(ending)
    }

    /// Returns the longest of the endings that the word has.
    fn ending<'e>(&self, endings: &[&'e str]) -> Option<&'e str> {
        let found = endings.iter().filter(|ending| self.ends_with(ending));
        found.max_by_key(|ending| ending.len()).copied()
    }

    /// Returns whether an ending of so many letters is in a region.
    fn is_in(&self, region: usize, length: usize) -> bool {
        self.word.len() >= region + length
    }

    fn cut(&mut self, length: usize) {
        self.word.truncate(self.word.len() - length);
    }

    fn replace(&mut self, length: usize, with: &str) {
        self.word.truncate(self.word.len() - length);
        self.word.extend(with.chars());
    }

    fn has_vowel(&self, end: usize) -> bool {
        self.word[..end].iter().copied().any(is_vowel)
    }

    /// Returns whether the letters before `end` are a short syllable.
    fn ends_short(&self, end: usize) -> bool {
        let word = &self.word[..end];
        match word {
            [.., a, b, c] => {
                !is_vowel(*a) && is_vowel(*b) && !is_vowel(*c) && !matches!(c, 'w' | 'x' | 'Y')
            }
            [a, b] => is_vowel(*a) && !is_vowel(*b),
            _ => false,
        }
    }

    fn is_short(&self) -> bool {
        self.r1 >= self.word.len() && self.ends_short(self.word.len())
    }

    fn step_0(&mut self) {
        if let Some(ending) = self.ending(&["'s'", "'s", "'"]) {
            self.cut(ending.len());
        }
    }

    fn step_1a(&mut self) {
        match self.ending(&["sses", "ied", "ies", "us", "ss", "s"]) {
            Some("sses") => self.cut(2),
            Some("ied" | "ies") => match self.word.len() > 4 {
                true => self.cut(2),
                false => self.cut(1),
            },
            Some("s") if self.word.len() >= 2 && self.has_vowel(self.word.len() - 2) => {
                self.cut(1);
            }
            _ => {}
        }
    }

    fn step_1b(&mut self) {
        let Some(ending) = self.ending(&["eedly", "ingly", "edly", "eed", "ing", "ed"]) else {
            return;
        };
        let length = ending.len();
        if ending.starts_with("eed") {
            if self.is_in(self.r1, length) {
                self.replace(length, "ee");
            }
            return;
        }
        if !self.has_vowel(self.word.len() - length) {
            return;
        }
        self.cut(length);
        if self.ending(&["at", "bl", "iz"]).is_some() {
            self.word.push('e');
        } else if self.ending(&DOUBLES).is_some() {
            self.cut(1);
        } else if self.is_short() {
            self.word.push('e');
        }
    }

    fn step_1c(&mut self) {
        if let [.., before, 'y' | 'Y'] = self.word[..]
            && self.word.len() > 2
            && !is_vowel(before)
        {
            let last = self.word.len() - 1;
            self.word[last] = 'i';
        }
    }

    fn step_2(&mut self) {
        const ENDINGS: [(&str, &str); 24] = [
            ("ization", "ize"),
            ("ational", "ate"),
            ("fulness", "ful"),
            ("ousness", "ous"),
            ("iveness", "ive"),
            ("tional", "tion"),
            ("biliti", "ble"),
            ("lessli", "less"),
            ("entli", "ent"),
            ("ation", "ate"),
            ("alism", "al"),
            ("aliti", "al"),
            ("ousli", "ous"),
            ("iviti", "ive"),
            ("fulli", "ful"),
            ("enci", "ence"),
            ("anci", "ance"),
            ("abli", "able"),
            ("izer", "ize"),
            ("ator", "ate"),
            ("alli", "al"),
            ("bli", "ble"),
            ("ogi", "og"),
            ("li", ""),
        ];
        let endings: Vec<&str> = ENDINGS.iter().map(|(ending, _)| *ending).collect();
        let Some(ending) = self.ending(&endings) else {
            return;
        };
        let length = ending.len();
        if !self.is_in(self.r1, length) {
            return;
        }
        let before = self.word.len().checked_sub(length + 1);
        let before = before.map(|position| self.word[position]);
        match ending {
            "ogi" => {
                if before == Some('l') {
                    self.cut(1);
                }
            }
            "li" => {
                let fits = matches!(
                    before,
                    Some('c' | 'd' | 'e' | 'g' | 'h' | 'k' | 'm' | 'n' | 'r' | 't')
                );
                if fits {
                    self.cut(2);
                }
            }
            _ => {
                let with = ENDINGS.iter().find(|(each, _)| *each == ending);
                self.replace(length, with.map_or("", |(_, with)| with));
            }
        }
    }

    fn step_3(&mut self) {
        const ENDINGS: [(&str, &str); 9] = [
            ("ational", "ate"),
            ("tional", "tion"),
            ("alize", "al"),
            ("icate", "ic"),
            ("iciti", "ic"),
            ("ative", ""),
            ("ical", "ic"),
            ("ness", ""),
            ("ful", ""),
        ];
        let endings: Vec<&str> = ENDINGS.iter().map(|(ending, _)| *ending).collect();
        let Some(ending) = self.ending(&endings) else {
            return;
        };
        let length = ending.len();
        if !self.is_in(self.r1, length) || ending == "ative" && !self.is_in(self.r2, length) {
            return;
        }
        let with = ENDINGS.iter().find(|(each, _)| *each == ending);
        self.replace(length, with.map_or("", |(_, with)| with));
    }

    fn step_4(&mut self) {
        let endings = [
            "ement", "ance", "ence", "able", "ible", "ment", "ant", "ent", "ism", "ate", "iti",
            "ous", "ive", "ize", "ion", "al", "er", "ic",
        ];
        let Some(ending) = self.ending(&endings) else {
            return;
        };
        let length = ending.len();
        if !self.is_in(self.r2, length) {
            return;
        }
        let before = self.word.len().checked_sub(length + 1);
        let before = before.map(|position| self.word[position]);
        if ending != "ion" || matches!(before, Some('s' | 't')) {
            self.cut(length);
        }
    }

    fn step_5(&mut self) {
        let length = self.word.len();
        match self.word.last() {
            Some('e') => {
                let in_r1 = self.is_in(self.r1, 1) && !self.ends_short(length - 1);
                if self.is_in(self.r2, 1) || in_r1 {
                    self.cut(1);
                }
            }
            Some('l') if self.is_in(self.r2, 1) && self.ends_with("ll") => self.cut(1),
            _ => {}
        }
    }
}

/// Returns where the region starts that is after the first letter that is no vowel and
/// follows a vowel, looking from `start`. It is empty if there is no such letter.
fn region(word: &[char], start: usize) -> usize {
    let mut position = start;
    while position < word.len() && !is_vowel(word[position]) {
        position += 1;
    }
    while position < word.len() && is_vowel(word[position]) {
        position += 1;
    }
    (position + 1).min(word.len())
}

#[cfg(test)]
mod tests {
    use super::stem;

    #[test]
    fn words_get_the_stems_that_postgresql_gives_them() {
        // Each was compared with `ts_lexize('english_stem', word)` of PostgreSQL 17. These
        // are one of every 20 words of a dictionary with 100,000 of them, which all had the
        // same stem.
        let expected = include_str!("stems.txt");
        let mut count = 0;
        let mut wrong = Vec::new();
        for line in expected.lines() {
            let (word, wanted) = line.split_once(' ').unwrap();
            if stem(word) != wanted {
                wrong.push(format!("{word}: {} and not {wanted}", stem(word)));
            }
            count += 1;
        }
        assert!(
            wrong.is_empty(),
            "{} are wrong: {:?}",
            wrong.len(),
            &wrong[..wrong.len().min(60)]
        );
        assert!(count > 1000);
    }
}
