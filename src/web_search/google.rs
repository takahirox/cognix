use super::{Markup, query_value};
use reqwest::Url;
use serde_json::Value;
use std::borrow::Cow;

pub(super) const ENDPOINT: &str = "https://www.google.com/search";

pub(super) fn challenge_redirect(request: &Url, location: &Url) -> bool {
    matches!(
        location.host_str(),
        Some("sorry.google.com" | "consent.google.com")
    ) || ((request.origin() == location.origin()
        || matches!(location.host_str(), Some("www.google.com" | "google.com")))
        && (location.path() == "/sorry" || location.path().starts_with("/sorry/")))
}

pub(super) fn parse(body: &[u8]) -> Result<Vec<Value>, &'static str> {
    Markup {
        cards: "#search :is(.g, .tF2Cxc)",
        link: "a:has(h3)",
        title: "a h3",
        snippet: ".VwiC3b, .IsZvec",
        challenge: "#captcha-form, form[action^='/sorry/'], form[action^='https://consent.google.com/']",
        empty: "#topstuff",
        empty_text: "did not match any documents",
    }
    .parse(body, |href| match href.split(['?', '#']).next()? {
        "/url" | "//www.google.com/url" | "https://www.google.com/url" => {
            query_value(href, "url").or_else(|| query_value(href, "q")).map(Cow::Owned)
        }
        _ => Some(Cow::Borrowed(href)),
    })
}
