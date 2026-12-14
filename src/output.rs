use std::sync::Mutex;

use anyhow::{anyhow, Result};
use zhhz::{Config, Converter};

pub struct OutputConverter {
    converter: Mutex<Converter>,
}

impl Default for OutputConverter {
    fn default() -> Self {
        Self {
            converter: Mutex::new(Converter::new(Config::S2twp)),
        }
    }
}

impl OutputConverter {
    pub fn to_taiwan_traditional(&self, content: &str) -> Result<String> {
        let converter = self
            .converter
            .lock()
            .map_err(|_| anyhow!("OpenCC s2twp converter lock is poisoned"))?;
        Ok(converter.convert(content))
    }
}

/// Splits text at Unicode scalar boundaries according to an adapter's message limit.
pub fn split_message(content: &str, limit: usize) -> Vec<String> {
    assert!(limit > 0, "message chunk limit must be greater than zero");

    let mut chunks = Vec::new();
    let mut chunk = String::new();
    let mut chunk_len = 0;

    for character in content.chars() {
        if chunk_len == limit {
            chunks.push(std::mem::take(&mut chunk));
            chunk_len = 0;
        }

        chunk.push(character);
        chunk_len += 1;
    }

    if !chunk.is_empty() {
        chunks.push(chunk);
    }

    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_simplified_chinese_to_taiwan_traditional_and_terms() {
        let converter = OutputConverter::default();
        assert_eq!(
            converter
                .to_taiwan_traditional("汉字、软件、信息与鼠标")
                .unwrap(),
            "漢字、軟體、資訊與滑鼠"
        );
    }

    #[test]
    fn leaves_non_chinese_text_and_unicode_intact() {
        let converter = OutputConverter::default();
        let input = "**Hello** <@123> 🦀\n已经存在";
        assert_eq!(
            converter.to_taiwan_traditional(input).unwrap(),
            "**Hello** <@123> 🦀\n已經存在"
        );
    }

    #[test]
    fn splits_long_messages_without_over_limit_chunks() {
        let chunks = split_message("abcdefghij", 4);
        assert_eq!(chunks, ["abcd", "efgh", "ij"]);
    }

    #[test]
    fn splits_unicode_at_character_boundaries() {
        let content = "你好🦀世界再見";
        let chunks = split_message(content, 3);
        assert_eq!(chunks, ["你好🦀", "世界再", "見"]);
        assert_eq!(chunks.concat(), content);
        assert!(chunks.iter().all(|chunk| chunk.chars().count() <= 3));
    }

    #[test]
    fn converted_replies_still_split_at_character_boundaries() {
        let converter = OutputConverter::default();
        let converted = converter
            .to_taiwan_traditional("汉字🦀软件信息再见")
            .unwrap();
        assert_eq!(converted, "漢字🦀軟體資訊再見");

        let chunks = split_message(&converted, 3);
        assert_eq!(chunks, ["漢字🦀", "軟體資", "訊再見"]);
        assert_eq!(chunks.concat(), converted);
        assert!(chunks.iter().all(|chunk| chunk.chars().count() <= 3));
    }

    #[test]
    fn short_and_empty_messages_have_expected_chunks() {
        assert_eq!(split_message("你好", 4), ["你好"]);
        assert!(split_message("", 4).is_empty());
    }
}
