use anyhow::Context;
use fieldwork_db::db::Pool;
use std::path::Path;

pub use fieldwork::cards::{
    card_to_json, classify_card_type, decode_html_entities, extract_first_url, parse_html_title,
    parse_og_tags, CardData,
};

/// Fetch OG metadata for a URL and store the card in the database.
/// Designed to be called from a spawned background task.
pub async fn fetch_and_store(
    pool: &Pool,
    post_id: &str,
    url: &str,
    _data_dir: &Path,
    client: &reqwest::Client,
    domain: &str,
) -> anyhow::Result<()> {
    // SSRF guard
    let parsed = url::Url::parse(url)?;
    if let Some(host) = parsed.host_str() {
        if crate::server::is_private_host_resolved(host).await {
            anyhow::bail!("card URL resolves to private host: {url}");
        }
    }

    // Fetch with size limit (1MB for HTML)
    let resp = client
        .get(url)
        .header("User-Agent", format!("Broadside/0.2 (+https://{domain})"))
        .send()
        .await
        .context("fetching card URL")?;

    if !resp.status().is_success() {
        anyhow::bail!("card fetch returned {}", resp.status());
    }

    let body = crate::http::read_body_limited(resp, 1024 * 1024)
        .await
        .context("reading card body")?;

    // Parse OG tags from first 100KB of HTML
    let scan_limit = body.len().min(102400);
    let text = String::from_utf8_lossy(&body[..scan_limit]);
    let tags = parse_og_tags(&text);

    let raw_title = tags
        .get("og:title")
        .or_else(|| tags.get("twitter:title"))
        .cloned()
        .or_else(|| parse_html_title(&text))
        .unwrap_or_default();
    let raw_desc = tags
        .get("og:description")
        .or_else(|| tags.get("twitter:description"))
        .cloned()
        .unwrap_or_default();
    let raw_image = tags
        .get("og:image")
        .or_else(|| tags.get("twitter:image"))
        .or_else(|| tags.get("twitter:image:src"))
        .cloned()
        .unwrap_or_default();
    let raw_site = tags.get("og:site_name").cloned().unwrap_or_default();
    let og_type = tags.get("og:type").cloned().unwrap_or_default();

    let title_decoded = decode_html_entities(&raw_title);
    let desc_decoded = decode_html_entities(&raw_desc);
    let image_decoded = decode_html_entities(&raw_image);
    let site_decoded = decode_html_entities(&raw_site);

    let has_video_tag = tags.contains_key("og:video");
    let has_image = !raw_image.is_empty();
    let has_title = !raw_title.is_empty();
    let card_type = classify_card_type(&og_type, has_video_tag, has_image, has_title);

    // Skip if we got nothing useful
    if title_decoded.is_empty() && desc_decoded.is_empty() {
        return Ok(());
    }

    // Sanitize remote-supplied metadata: strip HTML and cap field lengths
    let mut title = crate::sanitize::html_to_text(&title_decoded);
    let mut description = crate::sanitize::html_to_text(&desc_decoded);
    let mut site_name = crate::sanitize::html_to_text(&site_decoded);
    crate::sanitize::truncate_utf8(&mut title, 512);
    crate::sanitize::truncate_utf8(&mut description, 2048);
    crate::sanitize::truncate_utf8(&mut site_name, 256);

    let now = chrono::Utc::now().timestamp();

    let image = if image_decoded.starts_with("https://") {
        Some(image_decoded)
    } else {
        None
    };
    let card_row = fieldwork_db::cards_db::CardRow {
        id: 0, // ignored by upsert_card
        url: url.to_string(),
        card_type,
        title,
        description,
        image_url: image,
        author_name: String::new(),
        author_url: String::new(),
        provider_name: site_name,
        provider_url: String::new(),
        html: String::new(),
        width: 0,
        height: 0,
        fetched_at: now,
        failed: false,
    };
    fieldwork_db::cards_db::upsert_card(pool, &card_row)
        .await
        .context("inserting link_card")?;

    let post_id_int: i64 = post_id
        .parse()
        .context("post_id is not a valid integer")?;
    fieldwork_db::cards_db::link_card_to_post(pool, post_id_int, url)
        .await
        .context("linking post to card")?;

    tracing::debug!(post_id, url, title = %raw_title, "card fetched");
    Ok(())
}

/// Get the card for a post (if any), for inclusion in AP Note objects.
pub async fn get_card_for_post(
    pool: &Pool,
    post_id: &str,
    _domain: &str,
) -> Option<serde_json::Value> {
    let post_id_int: i64 = post_id.parse().ok()?;

    let cards = fieldwork_db::cards_db::cards_for_post(pool, post_id_int).await.ok()?;
    let row = cards.into_iter().next()?;

    let mut card = serde_json::json!({
        "type": "Link",
        "href": row.url,
        "name": row.title,
    });

    if !row.description.is_empty() {
        card["summary"] = serde_json::Value::String(row.description);
    }
    if !row.provider_name.is_empty() {
        card["attributedTo"] = serde_json::Value::String(row.provider_name);
    }
    if let Some(ref img) = row.image_url {
        if !img.is_empty() {
            card["icon"] = serde_json::json!({
                "type": "Image",
                "url": img,
            });
        }
    }

    Some(card)
}

/// Spawn a background task to fetch the link preview card for a post.
/// Extracts the first URL from `content_html` and fetches its OG metadata.
// ponytail: owned Strings are required here — spawned tasks need 'static ownership,
// so callers must clone into these parameters. No way around it with tokio::spawn.
pub fn spawn_fetch(
    pool: Pool,
    post_id: String,
    content_html: String,
    data_dir: String,
    client: reqwest::Client,
    domain: String,
) {
    let url = match extract_first_url(&content_html) {
        Some(u) => u,
        None => return,
    };

    tokio::spawn(async move {
        if let Err(e) = fetch_and_store(
            &pool,
            &post_id,
            &url,
            Path::new(&data_dir),
            &client,
            &domain,
        )
        .await
        {
            tracing::debug!(post_id = %post_id, url = %url, error = %e, "card fetch failed");
        }
    });
}
