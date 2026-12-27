//! Microsoft's public store catalog
//! (`displaycatalog.mp.microsoft.com/v7.0/products/lookup`), for Microsoft
//! Store and Xbox app games: no key needed. A game is looked up by its
//! package family name. The answer lists its images by purpose: a tall
//! `Poster`, a square `BoxArt`, wide `SuperHeroArt` without a title, all on
//! Microsoft's image host.

use std::path::Path;

use serde::Deserialize;

use crate::{net, ArtError, FoundArt};

const API: &str = "https://displaycatalog.mp.microsoft.com/v7.0/products/lookup";
const IMAGE_HOST: &str = "//store-images.s-microsoft.com/";

/// Image purposes in order of preference.
const COVER_KINDS: &[&str] = &["Poster", "BrandedKeyArt", "BoxArt"];
const HERO_KINDS: &[&str] = &["SuperHeroArt", "TitledHeroArt", "Screenshot"];
/// Originals are up to 4K; the image host makes them smaller on request.
const COVER_WIDTH: u32 = 1200;
const HERO_WIDTH: u32 = 1920;

/// Image URLs for one game.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Images {
    pub cover: Option<String>,
    pub hero: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Answer {
    #[serde(default)]
    products: Vec<Product>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Product {
    #[serde(default)]
    localized_properties: Vec<Localized>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Localized {
    #[serde(default)]
    images: Vec<Image>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Image {
    #[serde(default)]
    image_purpose: String,
    #[serde(default)]
    uri: String,
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
}

/// Reads the catalog's answer. `None` when it names no product.
pub fn parse(json: &str) -> Result<Option<Images>, String> {
    let answer: Answer = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let Some(product) = answer.products.first() else {
        return Ok(None);
    };
    let images: Vec<&Image> = product
        .localized_properties
        .iter()
        .flat_map(|l| &l.images)
        // Only Microsoft's own image host is followed.
        .filter(|i| i.uri.starts_with(IMAGE_HOST) && !i.uri.contains(['?', '#']))
        .collect();
    let pick = |kinds: &[&str], max_width: u32, fits: fn(&Image) -> bool| {
        kinds.iter().find_map(|k| {
            let i = images.iter().find(|i| i.image_purpose == *k && fits(i))?;
            Some(if i.width > max_width {
                format!("https:{}?w={max_width}&q=90", i.uri)
            } else {
                format!("https:{}", i.uri)
            })
        })
    };
    Ok(Some(Images {
        cover: pick(COVER_KINDS, COVER_WIDTH, |_| true),
        // Some screenshots are of a phone held upright.
        hero: pick(HERO_KINDS, HERO_WIDTH, |i| i.width > i.height),
    }))
}

/// Looks a package family (`Name_PublisherId`) up. `Ok(None)` when the
/// store does not know it.
pub async fn lookup(http: &reqwest::Client, family: &str) -> Result<Option<Images>, ArtError> {
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');
    if family.is_empty() || !family.bytes().all(plain) {
        return Ok(None);
    }
    let resp = http
        .get(format!(
            "{API}?market=US&languages=en-US&alternateId=PackageFamilyName&value={family}&fieldsTemplate=details"
        ))
        .send()
        .await?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let text = resp.error_for_status()?.text().await?;
    parse(&text).map_err(ArtError::MsStore)
}

/// Downloads whichever of `want`'s missing assets `images` has into `dir`.
pub async fn fetch(
    http: &reqwest::Client,
    images: &Images,
    want: &FoundArt,
    dir: &Path,
) -> Result<FoundArt, ArtError> {
    let mut out = FoundArt::default();
    if let (None, Some(url)) = (&want.cover, &images.cover) {
        out.cover = Some(net::download(http, url, dir, "msstore_cover").await?);
    }
    if let (None, Some(url)) = (&want.hero, &images.hero) {
        out.hero = Some(net::download(http, url, dir, "msstore_hero").await?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(images: &str) -> String {
        format!(r#"{{"Products":[{{"LocalizedProperties":[{{"Images":[{images}]}}]}}]}}"#)
    }

    #[test]
    fn picks_images_by_purpose() {
        let json = answer(
            r#"{"ImagePurpose":"Screenshot","Width":3840,"Height":2160,"Uri":"//store-images.s-microsoft.com/image/shot"},
               {"ImagePurpose":"BoxArt","Width":2160,"Height":2160,"Uri":"//store-images.s-microsoft.com/image/box"},
               {"ImagePurpose":"Poster","Width":720,"Height":1080,"Uri":"//store-images.s-microsoft.com/image/poster"},
               {"ImagePurpose":"SuperHeroArt","Width":3840,"Height":2160,"Uri":"//store-images.s-microsoft.com/image/hero"}"#,
        );
        assert_eq!(
            parse(&json).unwrap(),
            Some(Images {
                cover: Some("https://store-images.s-microsoft.com/image/poster".into()),
                hero: Some("https://store-images.s-microsoft.com/image/hero?w=1920&q=90".into()),
            })
        );
    }

    #[test]
    fn falls_back_and_ignores_foreign_hosts() {
        let json = answer(
            r#"{"ImagePurpose":"Poster","Width":720,"Height":1080,"Uri":"//evil.example/poster"},
               {"ImagePurpose":"BoxArt","Width":600,"Height":600,"Uri":"//store-images.s-microsoft.com/image/box"},
               {"ImagePurpose":"Screenshot","Width":1080,"Height":1920,"Uri":"//store-images.s-microsoft.com/image/phone"}"#,
        );
        assert_eq!(
            parse(&json).unwrap(),
            Some(Images {
                cover: Some("https://store-images.s-microsoft.com/image/box".into()),
                hero: None,
            })
        );
    }

    #[test]
    fn unknown_games_and_garbage() {
        assert_eq!(parse(r#"{"Products":[]}"#).unwrap(), None);
        assert!(parse("<html>").is_err());
    }
}
