//! Text in photos: Windows' own offline OCR (Windows.Media.Ocr), English
//! letters (Roman Urdu reads fine; Urdu script is not read). Stored per
//! photo in ai.db and searched with "quoted words".

use rusqlite::{params, Connection};
use std::collections::{HashMap, HashSet};

fn table(c: &Connection) -> anyhow::Result<()> {
    c.execute_batch("CREATE TABLE IF NOT EXISTS ocr (key INTEGER PRIMARY KEY, text TEXT NOT NULL)")?;
    Ok(())
}

/// Photos already read (also those with no text).
pub fn done(c: &Connection) -> anyhow::Result<HashSet<i64>> {
    table(c)?;
    Ok(c.prepare("SELECT key FROM ocr")?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?)
}

pub fn put(c: &Connection, rows: &[(i64, String)]) -> anyhow::Result<()> {
    table(c)?;
    let tx = c.unchecked_transaction()?;
    for (k, t) in rows {
        tx.execute("INSERT OR REPLACE INTO ocr(key, text) VALUES (?1, ?2)", params![k, t])?;
    }
    tx.commit()?;
    Ok(())
}

/// Every photo's text (lower case), by thumbnail key; photos without text left out.
pub fn all(c: &Connection) -> anyhow::Result<HashMap<i64, String>> {
    table(c)?;
    let v: Vec<(i64, String)> = c.prepare("SELECT key, text FROM ocr WHERE text != ''")?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    Ok(v.into_iter().map(|(k, t)| (k, fold(&t))).collect())
}

/// Lower case, runs of spaces and line breaks made one space: what
/// "quoted" searches compare.
pub fn fold(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

#[cfg(windows)]
pub use win::Engine;

#[cfg(windows)]
mod win {
    use windows::core::HSTRING;
    use windows::Globalization::Language;
    use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
    use windows::Media::Ocr::OcrEngine;
    use windows::Security::Cryptography::CryptographicBuffer;

    pub struct Engine {
        e: OcrEngine,
        lang: String,
        max: u32,
    }

    impl Engine {
        pub fn new() -> anyhow::Result<Engine> {
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
            }
            // English first (Roman Urdu is English letters), else the user's languages
            let e = Language::CreateLanguage(&HSTRING::from("en-US"))
                .and_then(|l| OcrEngine::TryCreateFromLanguage(&l))
                .or_else(|_| OcrEngine::TryCreateFromUserProfileLanguages())
                .map_err(|e| anyhow::anyhow!("Windows OCR isn't available: {e}"))?;
            let lang = e.RecognizerLanguage().and_then(|l| l.DisplayName()).map(|s| s.to_string()).unwrap_or_default();
            let max = OcrEngine::MaxImageDimension().unwrap_or(2600);
            Ok(Engine { e, lang, max })
        }

        pub fn language(&self) -> &str {
            &self.lang
        }

        /// The text in a picture, lines joined by line breaks.
        pub fn read(&mut self, img: &image::RgbaImage) -> anyhow::Result<String> {
            let mut img = std::borrow::Cow::Borrowed(img);
            if img.width().max(img.height()) > self.max {
                let k = self.max as f32 / img.width().max(img.height()) as f32;
                let (w, h) = (((img.width() as f32 * k) as u32).max(1), ((img.height() as f32 * k) as u32).max(1));
                img = std::borrow::Cow::Owned(image::imageops::resize(img.as_ref(), w, h, image::imageops::FilterType::Triangle));
            }
            // BGRA
            let mut px = img.as_raw().clone();
            for p in px.chunks_exact_mut(4) {
                p.swap(0, 2);
            }
            let buf = CryptographicBuffer::CreateFromByteArray(&px)?;
            let bmp = SoftwareBitmap::CreateCopyFromBuffer(&buf, BitmapPixelFormat::Bgra8, img.width() as i32, img.height() as i32)?;
            let r = self.e.RecognizeAsync(&bmp)?.join()?;
            let mut out = Vec::new();
            for line in r.Lines()? {
                out.push(line.Text()?.to_string());
            }
            Ok(out.join("\n"))
        }
    }
}

/// Elsewhere there is no Windows OCR.
#[cfg(not(windows))]
pub struct Engine;

#[cfg(not(windows))]
impl Engine {
    pub fn new() -> anyhow::Result<Engine> {
        anyhow::bail!("text reading needs Windows")
    }
    pub fn language(&self) -> &str {
        ""
    }
    pub fn read(&mut self, _img: &image::RgbaImage) -> anyhow::Result<String> {
        anyhow::bail!("text reading needs Windows")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_phrases_match_folded_text() {
        let t = fold("Order  #4512\nShipped to\nGulshan-e-Iqbal");
        assert!(["order #4512", "shipped to gulshan", "iqbal"].iter().all(|p| t.contains(p)));
    }
}
