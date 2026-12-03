use super::{ACCESS_CHALLENGE, Fetch, Markup, query_value};
use reqwest::Url;
use serde_json::Value;
use std::borrow::Cow;

pub(super) const ENDPOINT: &str = "https://www.google.com/search";

pub(super) fn is_challenge_redirect(location: &Fetch) -> bool {
    let Ok(url) = Url::parse(location.url()) else {
        return false;
    };
    match url.host_str() {
        Some("consent.google.com" | "sorry.google.com") => true,
        Some("www.google.com") => {
            matches!(url.path(), "/sorry" | "/httpservice/retry/enablejs")
                || url.path().starts_with("/sorry/")
        }
        _ => false,
    }
}

pub(super) fn parse(body: &[u8]) -> Result<Vec<Value>, &'static str> {
    // The interstitial puts a meta refresh inside noscript, where the HTML
    // parser treats it as text. Recognize the refresh without visiting its URL.
    let refresh = b"content=\"0;url=/httpservice/retry/enablejs?";
    if body.windows(refresh.len()).any(|part| part == refresh) {
        return Err(ACCESS_CHALLENGE);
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
    .parse(body, |href| match href.split(['?', '#']).next()? {
        "/url" | "//www.google.com/url" | "https://www.google.com/url" => {
            query_value(href, "url").or_else(|| query_value(href, "q")).map(Cow::Owned)
        }
        _ => Some(Cow::Borrowed(href)),
    })
}
