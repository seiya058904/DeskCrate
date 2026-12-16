//! Minimal single-field text editing model (rename box, filter box).
//! Rendering and IME placement live with the owning window.

#[derive(Clone, Debug, Default)]
pub struct TextInput {
    chars: Vec<char>,
    /// Caret position (char index).
    pub caret: usize,
    /// Selection anchor (char index); selection is `anchor..caret` (unordered).
    pub anchor: usize,
}

impl TextInput {
    pub fn new(text: &str) -> Self {
        let chars: Vec<char> = text.chars().collect();
        let n = chars.len();
        TextInput { chars, caret: n, anchor: n }
    }

    pub fn text(&self) -> String {
        self.chars.iter().collect()
    }

    pub fn len(&self) -> usize {
        self.chars.len()
    }

    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    pub fn select(&mut self, from: usize, to: usize) {
        self.anchor = from.min(self.len());
        self.caret = to.min(self.len());
    }

    pub fn select_all(&mut self) {
        self.select(0, self.len());
    }

    pub fn selection(&self) -> (usize, usize) {
        (self.anchor.min(self.caret), self.anchor.max(self.caret))
    }

    pub fn has_selection(&self) -> bool {
        self.anchor != self.caret
    }

    fn delete_selection(&mut self) -> bool {
        let (a, b) = self.selection();
        if a == b {
            return false;
        }
        self.chars.drain(a..b);
        self.caret = a;
        self.anchor = a;
        true
    }

    pub fn insert(&mut self, s: &str) {
        self.delete_selection();
        for c in s.chars().filter(|c| !c.is_control()) {
            self.chars.insert(self.caret, c);
            self.caret += 1;
        }
        self.anchor = self.caret;
    }

    pub fn backspace(&mut self) {
        if !self.delete_selection() && self.caret > 0 {
            self.caret -= 1;
            self.chars.remove(self.caret);
            self.anchor = self.caret;
        }
    }

    pub fn delete(&mut self) {
        if !self.delete_selection() && self.caret < self.len() {
            self.chars.remove(self.caret);
        }
    }

    pub fn move_to(&mut self, pos: usize, extend: bool) {
        self.caret = pos.min(self.len());
        if !extend {
            self.anchor = self.caret;
        }
    }

    pub fn left(&mut self, extend: bool) {
        if !extend && self.has_selection() {
            let (a, _) = self.selection();
            self.move_to(a, false);
        } else {
            self.move_to(self.caret.saturating_sub(1), extend);
        }
    }

    pub fn right(&mut self, extend: bool) {
        if !extend && self.has_selection() {
            let (_, b) = self.selection();
            self.move_to(b, false);
        } else {
            self.move_to(self.caret + 1, extend);
        }
    }

    fn prev_word_pos(&self) -> usize {
        let mut i = self.caret;
        while i > 0 && self.chars[i - 1].is_whitespace() {
            i -= 1;
        }
        if i == 0 {
            return 0;
        }
        let word = is_word_char(self.chars[i - 1]);
        while i > 0 && !self.chars[i - 1].is_whitespace() && is_word_char(self.chars[i - 1]) == word {
            i -= 1;
        }
        i
    }

    fn next_word_pos(&self) -> usize {
        let n = self.chars.len();
        let mut i = self.caret;
        if i < n && !self.chars[i].is_whitespace() {
            let word = is_word_char(self.chars[i]);
            while i < n && !self.chars[i].is_whitespace() && is_word_char(self.chars[i]) == word {
                i += 1;
            }
        }
        while i < n && self.chars[i].is_whitespace() {
            i += 1;
        }
        i
    }

    pub fn word_left(&mut self, extend: bool) {
        let pos = self.prev_word_pos();
        self.move_to(pos, extend);
    }

    pub fn word_right(&mut self, extend: bool) {
        let pos = self.next_word_pos();
        self.move_to(pos, extend);
    }

    pub fn backspace_word(&mut self) {
        if !self.delete_selection() && self.caret > 0 {
            let pos = self.prev_word_pos();
            self.chars.drain(pos..self.caret);
            self.caret = pos;
            self.anchor = pos;
        }
    }

    pub fn delete_word(&mut self) {
        if !self.delete_selection() && self.caret < self.len() {
            let pos = self.next_word_pos();
            self.chars.drain(self.caret..pos);
        }
    }

    pub fn selected_text(&self) -> String {
        let (a, b) = self.selection();
        self.chars[a..b].iter().collect()
    }

    /// UTF-16 offset of a char index (DirectWrite positions are UTF-16).
    pub fn utf16_at(&self, char_idx: usize) -> u32 {
        self.chars[..char_idx.min(self.len())].iter().map(|c| c.len_utf16() as u32).sum()
    }

    /// Char index for a UTF-16 offset.
    pub fn char_at_utf16(&self, pos: u32) -> usize {
        let mut acc = 0u32;
        for (i, c) in self.chars.iter().enumerate() {
            if acc >= pos {
                return i;
            }
            acc += c.len_utf16() as u32;
        }
        self.len()
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_reserved_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end();
    if stem.len() == 3 {
        return stem.eq_ignore_ascii_case("CON")
            || stem.eq_ignore_ascii_case("PRN")
            || stem.eq_ignore_ascii_case("AUX")
            || stem.eq_ignore_ascii_case("NUL");
    }
    if stem.len() == 4 {
        let b = stem.as_bytes();
        let prefix = &stem[..3];
        if (prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT")) && (b'1'..=b'9').contains(&b[3]) {
            return true;
        }
    }
    false
}

/// Characters and reserved device names Windows forbids in file names.
pub fn valid_file_name(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty()
        && t != "."
        && t != ".."
        && !t.ends_with('.')
        && !is_reserved_device_name(t)
        && !s.chars().any(|c| "\\/:*?\"<>|".contains(c) || (c as u32) < 32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing() {
        let mut t = TextInput::new("报告.txt");
        t.select(0, 2);
        t.insert("总结");
        assert_eq!(t.text(), "总结.txt");
        t.move_to(0, false);
        t.delete();
        assert_eq!(t.text(), "结.txt");
        t.select_all();
        t.backspace();
        assert!(t.is_empty());
        let t = TextInput::new("a😀b");
        assert_eq!(t.utf16_at(2), 3);
        assert_eq!(t.char_at_utf16(3), 2);
    }

    #[test]
    fn word_navigation_and_deletion() {
        let mut t = TextInput::new("hello world-foo bar");
        t.word_left(false);
        assert_eq!(t.caret, 16);
        t.word_left(true);
        assert_eq!(t.selected_text(), "foo ");
        t.backspace_word();
        assert_eq!(t.text(), "hello world-bar");
        t.move_to(0, false);
        t.word_right(false);
        assert_eq!(t.caret, 6);
        t.delete_word();
        assert_eq!(t.text(), "hello -bar");
        t.move_to(t.len(), false);
        t.backspace_word();
        assert_eq!(t.text(), "hello -");
    }

    #[test]
    fn file_names() {
        assert!(valid_file_name("新建 文档.txt"));
        assert!(valid_file_name("COM0.txt"));
        assert!(valid_file_name("console.txt"));
        assert!(!valid_file_name("a:b"));
        assert!(!valid_file_name("  "));
        assert!(!valid_file_name("name."));
        assert!(!valid_file_name("CON"));
        assert!(!valid_file_name("nul.txt"));
        assert!(!valid_file_name("Com1.log"));
        assert!(!valid_file_name("lpt9 .doc"));
    }
}
