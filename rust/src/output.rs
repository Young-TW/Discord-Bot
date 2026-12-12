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
}
