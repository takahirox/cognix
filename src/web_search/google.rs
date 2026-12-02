use super::{JAVASCRIPT_INTERSTITIAL, Markup, parse_search_document, query_value};
use scraper::{Html, Selector};
use serde_json::Value;
use std::borrow::Cow;

pub(super) const ENDPOINT: &str = "https://www.google.com/search";

pub(super) fn parse(body: &[u8]) -> Result<Vec<Value>, &'static str> {
    let page = parse_search_document(body)?;
    let refresh = Selector::parse("meta[http-equiv='refresh' i]").expect("fixed refresh selector");
    let noscript = Selector::parse("noscript").expect("fixed noscript selector");
    let has_retry_refresh = |page: &Html| {
        page.select(&refresh)
            .filter_map(|meta| meta.attr("content"))
            .any(is_retry_refresh)
    };
    // The document parser treats <noscript> contents as raw text. Parse only
    // those contents as markup to inspect Google's refresh element.
    if has_retry_refresh(&page)
        || page.select(&noscript).any(|node| {
            let contents = node.text().collect::<String>();
            has_retry_refresh(&Html::parse_fragment(&contents))
        })
    {
        return Err(JAVASCRIPT_INTERSTITIAL);
    }
    Markup {
        cards: "#search :is(.g, .tF2Cxc)",
        link: "a:has(h3)",
        title: "a h3",
        snippet: ".VwiC3b, .IsZvec",
        challenge: "#captcha-form, form[action^='/sorry/'], form[action^='https://consent.google.com/']",
        empty: "#topstuff",
        empty_text: "did not match any documents",
    }
    .parse_page(&page, |href| match href.split(['?', '#']).next()? {
        "/url" | "//www.google.com/url" | "https://www.google.com/url" => {
            query_value(href, "url").or_else(|| query_value(href, "q")).map(Cow::Owned)
        }
        _ => Some(Cow::Borrowed(href)),
    })
}

fn is_retry_refresh(content: &str) -> bool {
    let Some((delay, destination)) = content.split_once(';') else {
        return false;
    };
    let Some((key, url)) = destination.split_once('=') else {
        return false;
    };
    delay.trim() == "0"
        && key.trim().eq_ignore_ascii_case("url")
        && url.trim().split(['?', '#']).next() == Some("/httpservice/retry/enablejs")
}
