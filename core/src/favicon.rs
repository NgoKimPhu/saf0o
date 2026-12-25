//! The icon of a network's block explorer, for networks that have no other one. The explorer learns the user's IP
//! address, but no account. Only networks that are on are asked for, each once after a start.

use reqwest::StatusCode;
use url::Url;

use crate::{
    Wallet,
    logos::{is_small_picture, own_icon},
    networks::has_mark,
    state::Main,
    wallet::Event,
    web::Ask,
};

const MAX_PAGE: usize = 1024 * 1024;
const MAX_ICON: usize = 256 * 1024;
const MAX_TRIES: usize = 4;
/// The screens draw icons smaller than this, so larger pictures only cost memory.
const WANTED: u32 = 32;

/// The explorer to ask for an icon, if the network has no other one.
pub(crate) fn explorer(main: &Main, chain: u64) -> Option<Url> {
    if has_mark(chain) || own_icon(main, chain).is_some() {
        return None;
    }
    Url::parse(&main.chain(chain)?.explorer).ok().filter(|url| url.domain().is_some())
}

/// The smallest size that is large enough comes first, then the largest of the others.
fn rank(size: u32) -> (bool, u32) {
    (size < WANTED, if size < WANTED { u32::MAX - size } else { size })
}

fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let small = tag.to_ascii_lowercase();
    let start = small.match_indices(&format!("{name}=")).find(|(at, _)| {
        small[..*at].ends_with(|before: char| before.is_ascii_whitespace() || before == '"' || before == '\'')
    });
    let value = &tag[start?.0 + name.len() + 1..];
    match value.chars().next()? {
        quote @ ('"' | '\'') => value[1..].split(quote).next(),
        _ => value.split(|end: char| end.is_ascii_whitespace() || end == '>').next(),
    }
}

/// Addresses of icons, the best first. Only on the explorer's own host, and no SVG: it is a program for the drawing code.
fn links(page: &str, base: &Url) -> Vec<Url> {
    let small = page.to_ascii_lowercase();
    let mut found: Vec<(u32, Url)> = Vec::new();
    for (at, _) in small.match_indices("<link") {
        let tag = page[at..].split('>').next().unwrap_or_default();
        let rel = attribute(tag, "rel").unwrap_or_default().to_ascii_lowercase();
        let Some(url) = attribute(tag, "href").and_then(|href| base.join(href).ok()) else { continue };
        if !rel.split_ascii_whitespace().any(|word| word == "icon" || word == "apple-touch-icon") {
            continue;
        }
        let size = attribute(tag, "sizes").and_then(|sizes| sizes.split(['x', 'X']).next()?.parse().ok());
        found.push((size.unwrap_or(if rel.contains("apple") { 180 } else { 48 }), url));
    }
    found.extend(base.join("/favicon.ico").ok().map(|url| (48, url)));
    found.retain(|(_, url)| url.origin() == base.origin() && !url.path().to_ascii_lowercase().ends_with(".svg"));
    found.sort_by_key(|(size, _)| rank(*size));
    let mut links: Vec<Url> = found.into_iter().map(|(_, url)| url).collect();
    links.dedup();
    links.truncate(MAX_TRIES);
    links
}

fn number(bytes: &[u8], at: usize, length: usize) -> Option<u32> {
    Some(bytes.get(at..at + length)?.iter().rev().fold(0, |sum, byte| sum << 8 | u32::from(*byte)))
}

/// Width, height and RGBA of a picture as `.ico` files hold it. Only with 32 bits per pixel: other kinds are rare now.
pub fn pixels(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    // The height counts a second, unused picture of the shape.
    let (width, height) = (number(bytes, 4, 4)?, number(bytes, 8, 4)? / 2);
    let plain = number(bytes, 0, 4)? == 40 && number(bytes, 14, 2)? == 32 && number(bytes, 16, 4)? == 0;
    if !plain || !(1..=256).contains(&width) || !(1..=256).contains(&height) {
        return None;
    }
    let rows = bytes.get(40..40 + (width * height * 4) as usize)?.chunks((width * 4) as usize).rev();
    let rgba: Vec<u8> = rows.flat_map(|row| row.chunks(4).flat_map(|p| [p[2], p[1], p[0], p[3]])).collect();
    // Without any alpha the shape is in the second picture.
    rgba.chunks(4).any(|pixel| pixel[3] > 0).then_some((width, height, rgba))
}

pub(crate) fn can_be_drawn(bytes: &[u8]) -> bool {
    is_small_picture(bytes) || pixels(bytes).is_some()
}

/// The picture itself: the whole file, or the best one in an `.ico` file.
fn picture(file: &[u8]) -> Option<Vec<u8>> {
    if !file.starts_with(&[0, 0, 1, 0]) {
        return is_small_picture(file).then(|| file.to_vec());
    }
    let entries = file[6.min(file.len())..].as_chunks::<16>().0.iter().take(number(file, 4, 2)? as usize);
    let mut found: Vec<(u32, &[u8])> = entries
        .filter_map(|entry| {
            let (length, start) = (number(entry, 8, 4)? as usize, number(entry, 12, 4)? as usize);
            // 256 does not fit in the byte and is written as 0.
            let width = if entry[0] == 0 { 256 } else { u32::from(entry[0]) };
            Some((width, file.get(start..start.checked_add(length)?)?))
        })
        .filter(|(_, bytes)| can_be_drawn(bytes))
        .collect();
    found.sort_by_key(|(width, _)| rank(*width));
    found.first().map(|(_, bytes)| bytes.to_vec())
}

async fn read(url: Url, limit: usize) -> Option<Vec<u8>> {
    let mut ask = Ask::get(url.as_str()).ok()?.limit(limit);
    ask.gateway = true;
    ask.bytes().await.ok().filter(|(status, _)| *status == StatusCode::OK).map(|(_, bytes)| bytes)
}

async fn download(explorer: Url) -> Option<Vec<u8>> {
    let page = read(explorer.clone(), MAX_PAGE).await.unwrap_or_default();
    for link in links(&String::from_utf8_lossy(&page), &explorer) {
        if let Some(found) = read(link, MAX_ICON).await.as_deref().and_then(picture) {
            return Some(found);
        }
    }
    None
}

impl Wallet {
    pub(crate) async fn load_favicons(&self) {
        let missing: Vec<Url> = self.read(|main| {
            let mut asked = self.explorers.lock().unwrap();
            let explorers = main.enabled_chains().into_iter().filter_map(|chain| explorer(main, chain.id));
            let missing = explorers.filter(|url| !self.favicon_file(url).exists());
            missing.filter(|url| asked.insert(url.to_string())).collect()
        });
        if missing.is_empty() || std::fs::create_dir_all(self.folder().join("logos")).is_err() {
            return;
        }
        let loads = missing.into_iter().map(async |url| {
            // An explorer that refuses is asked again after the next start.
            let Some(bytes) = download(url.clone()).await else { return };
            if std::fs::write(self.favicon_file(&url), bytes).is_ok() {
                self.emit(Event::Changed);
            }
        });
        futures_util::future::join_all(loads).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(page: &str) -> Vec<String> {
        links(page, &Url::parse("https://scan.example/main").unwrap()).into_iter().map(String::from).collect()
    }

    #[test]
    fn a_page_leads_only_to_pictures_on_its_own_host() {
        let page = r#"<LINK rel="icon" sizes="16x16" href="/16.png"/><link href=/48.png sizes=48x48 rel=icon>
            <link rel="icon" sizes="32x32" href="/32.png"/><link rel="icon" href="https://tracker.example/a.png">
            <link rel="icon" href="//10.0.0.1/a.png"><link rel="icon" href="/a.svg"><link rel="stylesheet" href="/a.css">"#;
        let expected = ["32.png", "48.png", "favicon.ico", "16.png"].map(|name| format!("https://scan.example/{name}"));
        assert_eq!(found(page), expected);
        // Cut or strange pages must not stop the wallet.
        for page in [
            "",
            "<link",
            "<link rel=icon href=",
            "<link rel=\"icon\" href=\"",
            "é<link rel='é",
            "<link rel=icon href=\u{130}",
        ] {
            assert!(found(page).contains(&expected[2]), "{page}");
        }
    }

    /// A bitmap of one color, in the order blue, green, red, alpha.
    fn bitmap(side: u32, color: [u8; 4]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for number in [40, side, side * 2, 1 | 32 << 16, 0, 0, 0, 0, 0, 0] {
            bytes.extend(u32::to_le_bytes(number));
        }
        bytes.extend(color.repeat((side * side) as usize));
        bytes
    }

    fn ico(pictures: &[(u8, Vec<u8>)]) -> Vec<u8> {
        let mut file = vec![0, 0, 1, 0, pictures.len() as u8, 0];
        let mut start = 6 + 16 * pictures.len();
        for (width, bytes) in pictures {
            file.extend([*width, *width, 0, 0, 1, 0, 32, 0]);
            file.extend((bytes.len() as u32).to_le_bytes());
            file.extend((start as u32).to_le_bytes());
            start += bytes.len();
        }
        pictures.iter().for_each(|(_, bytes)| file.extend(bytes));
        file
    }

    #[test]
    fn an_ico_file_gives_its_best_picture() {
        let (small, right) = (bitmap(16, [1, 2, 3, 255]), bitmap(32, [1, 2, 3, 255]));
        let file = ico(&[(16, small), (48, bitmap(48, [0, 0, 0, 255])), (32, right.clone())]);
        assert_eq!(picture(&file), Some(right.clone()));
        let (width, height, rgba) = pixels(&right).unwrap();
        assert_eq!((width, height, &rgba[..4], rgba.len()), (32, 32, &[3, 2, 1, 255][..], 32 * 32 * 4));

        // The rows of a bitmap go from the bottom up.
        let mut two = bitmap(2, [0, 0, 0, 255]);
        two[40..44].copy_from_slice(&[9, 9, 9, 255]);
        assert_eq!(pixels(&two).unwrap().2[8], 9);
    }

    #[test]
    fn a_broken_or_huge_picture_is_refused() {
        let good = ico(&[(32, bitmap(32, [1, 2, 3, 255]))]);
        for length in 0..good.len() {
            assert_eq!(picture(&good[..length]), None, "{length}");
        }
        assert_eq!(pixels(&bitmap(32, [1, 2, 3, 0])), None);
        let mut huge = bitmap(2, [1; 4]);
        huge[4..12].fill(0xff);
        assert_eq!(pixels(&huge), None);
        let mut outside = good;
        outside[14..22].fill(0xff);
        assert_eq!(picture(&outside), None);
        assert_eq!(picture(b"<html>"), None);
    }
}
