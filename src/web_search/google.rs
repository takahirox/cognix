use super::{JAVASCRIPT_INTERSTITIAL, Markup, query_value};
use serde_json::Value;
use std::borrow::Cow;

pub(super) const ENDPOINT: &str = "https://www.google.com/search";

pub(super) fn parse(body: &[u8]) -> Result<Vec<Value>, &'static str> {
    // The refresh is inside <noscript>, which the HTML parser treats as text.
    let interstitial = b"0;url=/httpservice/retry/enablejs";
    if body
        .windows(interstitial.len())
        .any(|part| part == interstitial)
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
    .parse(body, |href| match href.split(['?', '#']).next()? {
        "/url" | "//www.google.com/url" | "https://www.google.com/url" => {
            query_value(href, "url").or_else(|| query_value(href, "q")).map(Cow::Owned)
        }
        _ => Some(Cow::Borrowed(href)),
    })
}
