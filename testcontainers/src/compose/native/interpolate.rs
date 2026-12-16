use std::collections::HashMap;

use yaml_rust2::Yaml;

use super::document::{MAX_BYTES, MAX_SCALAR};

pub(super) fn identifier(name: &str) -> bool {
    !name.is_empty()
        && !name.as_bytes()[0].is_ascii_digit()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

pub(super) struct Interpolation<'a> {
    vars: &'a HashMap<String, String>,
    remaining: usize,
}

impl<'a> Interpolation<'a> {
    pub(super) fn new(vars: &'a HashMap<String, String>) -> Option<Self> {
        let mut budget = MAX_BYTES;
        for (key, value) in vars {
            budget = budget.checked_sub(key.len())?.checked_sub(value.len())?;
            if !identifier(key) || value.len() > MAX_SCALAR || value.chars().any(char::is_control) {
                return None;
            }
        }
        Some(Self {
            vars,
            remaining: MAX_BYTES,
        })
    }

    // Walk only values, never keys. A substituted string stays a single string,
    // even if the replacement looks like YAML or another variable reference.
    pub(super) fn apply(&mut self, node: &mut Yaml) -> Option<()> {
        match node {
            Yaml::Hash(map) => {
                for (key, value) in map.iter_mut() {
                    self.remaining = self.remaining.checked_sub(key.as_str()?.len())?;
                    self.apply(value)?;
                }
            }
            Yaml::Array(items) => {
                for value in items {
                    self.apply(value)?;
                }
            }
            // Only resource declarations admit these types. Keep their YAML
            // type so a quoted or interpolated string cannot select external.
            Yaml::Boolean(true) | Yaml::Null => self.remaining = self.remaining.checked_sub(4)?,
            Yaml::String(text) => {
                if text.contains('$') {
                    let mut output = String::new();
                    self.word(&mut text.as_str(), &mut output, 0, true)?;
                    *text = output;
                }
                self.remaining = self.remaining.checked_sub(text.len())?;
            }
            _ => return None,
        }
        Some(())
    }

    // Consume one word, including its closing brace. Check syntax even in
    // unselected branches, but only resolve references in the selected branch.
    fn word(&self, input: &mut &str, out: &mut String, depth: usize, emit: bool) -> Option<()> {
        if depth > 8 {
            return None;
        }
        // Balance literal braces in words such as ${A:-$${B}} even when
        // the fallback isn't selected. They are not variable delimiters.
        let mut braces = 0;
        while !input.is_empty() {
            if let Some(rest) = input.strip_prefix('$') {
                *input = rest;
                if let Some(rest) = input.strip_prefix('$') {
                    *input = rest;
                    if emit {
                        out.push('$');
                    }
                } else {
                    self.variable(input, out, depth, emit)?;
                }
            } else {
                let ch = input.chars().next()?;
                *input = &input[ch.len_utf8()..];
                if depth > 0 {
                    match ch {
                        '{' => braces += 1,
                        '}' if braces == 0 => return Some(()),
                        '}' => braces -= 1,
                        _ => (),
                    }
                }
                if emit {
                    out.push(ch);
                }
            }
            if out.len() > MAX_SCALAR {
                return None;
            }
        }
        (depth == 0).then_some(())
    }

    fn variable(&self, input: &mut &str, out: &mut String, depth: usize, emit: bool) -> Option<()> {
        let braced = input.starts_with('{');
        if braced {
            *input = &input[1..];
        }
        let len = input
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
            .count();
        let (name, rest) = input.split_at(len);
        if !identifier(name) {
            return None;
        }
        *input = rest;
        let value = self.vars.get(name);
        if !braced || input.starts_with('}') {
            if braced {
                *input = &input[1..];
            }
            if emit {
                out.push_str(value?);
            }
            return Some(());
        }
        let colon = input.starts_with(':');
        if colon {
            *input = &input[1..];
        }
        let present = value.filter(|v| !colon || !v.is_empty());
        let use_word = match input.as_bytes().first()? {
            b'-' => present.is_none(),
            b'+' => present.is_some(),
            b'?' if !emit || present.is_some() => false,
            _ => return None,
        };
        *input = &input[1..];
        if emit && !use_word {
            if let Some(value) = present {
                out.push_str(value);
            }
        }
        self.word(input, out, depth + 1, emit && use_word)
    }
}
