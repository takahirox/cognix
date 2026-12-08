//! Search request construction and normalization of untrusted result fields.
use crate::network::{BrokerResponse, Fetch};
use scraper::{Html, Selector};
use serde_json::{Value, json};
use std::{borrow::Cow, collections::HashSet, str::FromStr};

mod bing;
mod duckduckgo;
mod google;
pub(crate) mod renderer;

const MAX_RESULTS: usize = 5;
const MAX_URL_BYTES: usize = 1024;
// Leave room in the default session context for the selected page and a reply.
const MAX_SERIALIZED_RESULTS_BYTES: usize = 2560;
const ACCESS_CHALLENGE: &str = "Search provider returned an access challenge";
const UNRECOGNIZED_RESULTS: SearchError =
    SearchError::Invalid("Search provider returned an unrecognized results page");

enum SearchError {
    Stop(&'static str),
    Invalid(&'static str),
}

pub(crate) const SEARXNG_UNCONFIGURED: &str =
    "Web search is disabled. Set COGNIX_SEARXNG_URL to a SearXNG search endpoint";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Engine {
    Searxng,
    Google,
    Bing,
    DuckDuckGo,
}

impl FromStr for Engine {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "searxng" => Ok(Self::Searxng),
            "google" => Ok(Self::Google),
            "bing" => Ok(Self::Bing),
            "duckduckgo" => Ok(Self::DuckDuckGo),
            _ => Err("COGNIX_SEARCH_ENGINE must be searxng, google, bing or duckduckgo"),
        }
    }
}

impl Engine {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Searxng => "SearXNG",
            Self::Google => "Google",
            Self::Bing => "Bing",
            Self::DuckDuckGo => "DuckDuckGo",
        }
    }

    pub(crate) fn direct_restriction(self) -> Option<&'static str> {
        match self {
            Self::Searxng | Self::Google | Self::Bing => None,
            Self::DuckDuckGo => Some(
                "Direct DuckDuckGo search is disabled. Permission to extract and reuse its HTML results has not been confirmed",
            ),
        }
    }

    pub(crate) fn request(self, endpoint: Option<&str>, query: &str) -> Result<Fetch, String> {
        let (default_endpoint, extra_params): (_, &[(&str, &str)]) = match self {
            Self::Searxng => (None, &[("format", "json")]),
            Self::Google => (Some(google::ENDPOINT), google::QUERY_PARAMS),
            Self::Bing => (Some(bing::ENDPOINT), &[]),
            Self::DuckDuckGo => (Some(duckduckgo::ENDPOINT), &[]),
        };
        let endpoint = endpoint.or(default_endpoint).ok_or(SEARXNG_UNCONFIGURED)?;
        let fetch = Fetch::parse(endpoint).map_err(|error| match self {
            Self::Searxng => format!("Invalid COGNIX_SEARXNG_URL: {error}"),
            _ => error,
        })?;
        let mut pairs = vec![("q", query)];
        pairs.extend(extra_params);
        fetch.with_query_pairs(&pairs).ok_or_else(|| match self {
            Self::Searxng => {
                "COGNIX_SEARXNG_URL must be a search endpoint without query parameters".into()
            }
            _ => "Search endpoint must not contain query parameters".into(),
        })
    }

    fn response_restriction(self, status: u16, location: Option<&Fetch>) -> Option<&'static str> {
        match status {
            401 | 403 | 451 => Some("Search provider denied access"),
            429 => Some("Search provider rate limit reached"),
            300..=399
                if self == Self::Google && location.is_some_and(google::is_challenge_redirect) =>
            {
                Some(ACCESS_CHALLENGE)
            }
            _ => None,
        }
    }

    pub(crate) fn incomplete_response_restriction(
        self,
        status: u16,
        location: Option<&Fetch>,
        body_prefix: &[u8],
    ) -> Option<&'static str> {
        self.response_restriction(status, location).or_else(|| {
            (self == Self::Google
                && (200..300).contains(&status)
                && google::prefix_has_challenge(body_prefix))
            .then_some(ACCESS_CHALLENGE)
        })
    }

    pub(crate) fn result(self, reply: &BrokerResponse) -> (Value, Option<&'static str>) {
        let mut page_structure = None;
        let mut parse = || {
            if let Some(reason) = self.response_restriction(reply.status, reply.location.as_ref()) {
                return Err(SearchError::Stop(reason));
            }
            match reply.status {
                200..=299 => (),
                300..=399 => {
                    return Err(SearchError::Invalid(
                        "Search provider returned an unexpected redirect",
                    ));
                }
                _ => {
                    return Err(SearchError::Invalid(
                        "Search provider did not return results. Check endpoint and service availability",
                    ));
                }
            }
            let (results, engines_unavailable) = match self {
                Self::Searxng => parse_searxng(&reply.body).map_err(SearchError::Invalid)?,
                Self::Google => {
                    let (results, summary) = google::parse(&reply.body);
                    page_structure = Some(summary);
                    (results?, false)
                }
                Self::Bing => (bing::parse(&reply.body)?, false),
                Self::DuckDuckGo => (duckduckgo::parse(&reply.body)?, false),
            };
            Ok(
                json!({"executed":true,"untrusted":true,"http_status":reply.status,
                "results":results,"engines_unavailable":engines_unavailable}),
            )
        };
        let failed = |error| json!({"status":"failed","executed":true,"http_status":reply.status,"error":error});
        let (mut outcome, stop) = match parse() {
            Ok(result) => (result, None),
            Err(SearchError::Stop(reason)) => (failed(reason), Some(reason)),
            Err(SearchError::Invalid(error)) => (failed(error), None),
        };
        if let Some(summary) = page_structure {
            outcome["page_structure"] = summary;
        }
        (outcome, stop)
    }
}

fn parse_searxng(body: &[u8]) -> Result<(Vec<Value>, bool), &'static str> {
    let payload: Value = serde_json::from_slice(body)
        .map_err(|_| "SearXNG did not return valid JSON. Check that JSON search is enabled")?;
    let items = payload["results"]
        .as_array()
        .ok_or("SearXNG response is missing its results array")?;
    let results = normalize(items.iter().filter_map(|item| {
        Some((
            item["title"].as_str().unwrap_or_default(),
            item["url"].as_str()?,
            item["content"].as_str().unwrap_or_default(),
        ))
    }))
    .unwrap_or_default();
    let engines_unavailable = payload["unresponsive_engines"]
        .as_array()
        .is_some_and(|engines| !engines.is_empty());
    Ok((results, engines_unavailable))
}

fn normalize(
    items: impl Iterator<Item = (impl AsRef<str>, impl AsRef<str>, impl AsRef<str>)>,
) -> Option<Vec<Value>> {
    let mut entries = items
        .filter_map(|(title, url, snippet)| {
            let url = url.as_ref();
            if url.len() > MAX_URL_BYTES {
                return None;
            }
            // Fragments are local to browsers and the GET broker rejects them.
            let fetch = Fetch::parse(url.split('#').next()?).ok()?;
            if fetch.url().len() > MAX_URL_BYTES {
                return None;
            }
            Some((title, fetch, snippet))
        })
        .peekable();
    entries.peek()?;
    let mut seen = HashSet::new();
    let mut results = Vec::new();
    let mut serialized_bytes = 2; // Array brackets.
    for (title, fetch, snippet) in entries {
        let url = fetch.url();
        if seen.contains(url) {
            continue;
        }
        let title = excerpt(title.as_ref(), 160);
        let snippet = excerpt(snippet.as_ref(), 320);
        let entry = json!({"title":title,"url":url,"snippet":snippet});
        // Tool results are serialized as JSON strings within the message history.
        let encoded = serde_json::to_string(&entry.to_string()).unwrap();
        let entry_bytes = encoded.len() - 2 + usize::from(!results.is_empty());
        if serialized_bytes + entry_bytes > MAX_SERIALIZED_RESULTS_BYTES {
            continue;
        }
        serialized_bytes += entry_bytes;
        seen.insert(url.to_owned());
        results.push(entry);
        if results.len() == MAX_RESULTS {
            break;
        }
    }
    Some(results)
}

struct Markup {
    cards: &'static str,
    link: &'static str,
    title: &'static str,
    snippet: &'static str,
    challenge: &'static str,
    empty: &'static str,
    empty_text: &'static str,
}

fn search_html(body: &[u8]) -> Result<&str, SearchError> {
    std::str::from_utf8(body).map_err(|_| UNRECOGNIZED_RESULTS)
}

impl Markup {
    fn has_challenge(&self, page: &Html) -> bool {
        let challenge = Selector::parse(self.challenge).expect("fixed challenge selector");
        page.select(&challenge).next().is_some()
    }

    fn parse(
        &self,
        body: &[u8],
        destination: impl Fn(&str) -> Option<Cow<'_, str>>,
    ) -> Result<Vec<Value>, SearchError> {
        let page = Html::parse_document(search_html(body)?);
        if self.has_challenge(&page) {
            return Err(SearchError::Stop(ACCESS_CHALLENGE));
        }
        self.parse_results(&page, destination)
    }

    fn parse_results(
        &self,
        page: &Html,
        destination: impl Fn(&str) -> Option<Cow<'_, str>>,
    ) -> Result<Vec<Value>, SearchError> {
        let selector = |pattern| Selector::parse(pattern).expect("fixed search selector");
        let cards = selector(self.cards);
        let link = selector(self.link);
        let title = selector(self.title);
        let snippet = selector(self.snippet);
        let mut matches = page.select(&cards).peekable();
        if matches.peek().is_none()
            && page
                .select(&selector(self.empty))
                .any(|element| element.text().collect::<String>().contains(self.empty_text))
        {
            return Ok(Vec::new());
        }
        normalize(matches.filter_map(|card| {
            let link = card.select(&link).next()?;
            let url = destination(link.attr("href")?)?;
            let title: String = card.select(&title).next()?.text().collect();
            if !title
                .chars()
                .any(|ch| !ch.is_whitespace() && !ch.is_control())
            {
                return None;
            }
            let snippet = card
                .select(&snippet)
                .next()
                .map(|element| element.text().collect::<String>())
                .unwrap_or_default();
            Some((title, url, snippet))
        }))
        .ok_or(UNRECOGNIZED_RESULTS)
    }
}

// Decode only known search-provider wrappers. Ordinary result links still go
// through Fetch validation, and no wrapper is followed over the network.
fn query_value(href: &str, key: &str) -> Option<String> {
    let suffix = href.split_once('?')?.1.split('#').next()?;
    let url = reqwest::Url::parse(&format!("https://example.invalid/?{suffix}")).ok()?;
    url.query_pairs()
        .find_map(|(name, value)| (name == key && !value.is_empty()).then(|| value.into_owned()))
}

fn excerpt(text: &str, limit: usize) -> String {
    let mut result = String::new();
    for word in text.split_whitespace() {
        if !result.is_empty() {
            result.push(' ');
        }
        for ch in word.chars().filter(|&ch| !ch.is_control()) {
            if result.len() + ch.len_utf8() > limit {
                return result.trim_end().to_owned();
            }
            result.push(ch);
        }
        if result.len() == limit {
            break;
        }
    }
    result.trim_end().to_owned()
}

#[cfg(test)]
pub(crate) const DIRECT_FIXTURES: [(Engine, &str, &str); 3] = [
    (
        Engine::Google,
        "google",
        include_str!("../tests/fixtures/web_search/google.html"),
    ),
    (
        Engine::Bing,
        "bing",
        include_str!("../tests/fixtures/web_search/bing.html"),
    ),
    (
        Engine::DuckDuckGo,
        "duckduckgo",
        include_str!("../tests/fixtures/web_search/duckduckgo.html"),
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn response(engine: Engine, status: u16, body: &str) -> Value {
        engine
            .result(&BrokerResponse {
                status,
                body: body.as_bytes().to_vec(),
                location: None,
            })
            .0
    }

    #[test]
    fn direct_search_encodes_the_query_for_one_fixed_destination() {
        for (engine, endpoint, extra) in [
            (Engine::Google, google::ENDPOINT, "&hl=en&ie=utf8&oe=utf8"),
            (Engine::Bing, bing::ENDPOINT, ""),
            (Engine::DuckDuckGo, duckduckgo::ENDPOINT, ""),
        ] {
            let query = "Rust & C++ #réf";
            assert_eq!(
                engine.request(None, query).unwrap().url(),
                format!("{endpoint}?q=Rust+%26+C%2B%2B+%23r%C3%A9f{extra}")
            );
        }
    }

    #[test]
    fn direct_search_returns_only_organic_results_with_valid_destinations() {
        for (engine, _, body) in DIRECT_FIXTURES {
            let result = response(engine, 200, body);
            assert_eq!(result["untrusted"], true, "{engine:?}: {result}");
            assert_eq!(
                result["results"],
                json!([
                    {"title":"Widget API & examples","url":"https://docs.example.invalid/reference","snippet":"Read the public reference."},
                    {"title":"Widget guide","url":"https://docs.example.invalid/guide","snippet":""},
                ]),
                "{engine:?}"
            );
        }
    }

    #[test]
    fn google_parses_current_organic_card_markup() {
        let body = include_str!("../tests/fixtures/web_search/google-organic-cards.html");
        let result = response(Engine::Google, 200, body);
        assert_eq!(result["untrusted"], true);
        assert_eq!(
            result["results"],
            json!([
                {"title":"Widget API & examples","url":"https://docs.example.invalid/reference","snippet":"Read the public reference."},
                {"title":"Widget guide","url":"https://docs.example.invalid/guide?lang=en&mode=cli","snippet":""},
            ])
        );
    }

    #[test]
    fn google_rendered_results_skip_incomplete_and_nested_wrappers() {
        let body = include_str!("../tests/fixtures/web_search/google-rendered-results.html");
        let result = response(Engine::Google, 200, body);
        assert_eq!(
            result["results"],
            json!([{"title":"Widget guide","url":"https://docs.example.invalid/guide","snippet":""}]),
            "{result}"
        );
        assert!(!result.to_string().contains("opaque-token"));
        assert!(!result.to_string().contains("/install"));
    }

    #[test]
    fn google_lightpanda_layout_preserves_organic_redirects_and_direct_links() {
        let body = include_str!("../tests/fixtures/web_search/google-lightpanda-organic.html");
        let result = response(Engine::Google, 200, body);
        assert_eq!(result["untrusted"], true);
        assert_eq!(
            result["page_structure"]["classification"],
            "organic_results"
        );
        assert_eq!(result["page_structure"]["organic_cards"], 2);
        assert_eq!(result["page_structure"]["noscript_retry"], true);
        assert_eq!(
            result["results"],
            json!([
                {"title":"Install Widget","url":"https://www.google.com/url?opi=1&q=synthetic-target_1&sa=U&uoh=1&ved=synthetic-result&usg=synthetic-signature","snippet":""},
                {"title":"Widget guide","url":"https://docs.example.invalid/guide","snippet":""},
            ])
        );
    }

    #[test]
    fn google_inert_retry_is_independent_of_extractable_links() {
        let body = include_str!("../tests/fixtures/web_search/google-lightpanda-organic.html")
            .replace("href=", "data-disabled-link=");
        let reply = BrokerResponse {
            status: 200,
            body: body.into_bytes(),
            location: None,
        };
        let (result, stop) = Engine::Google.result(&reply);
        assert_eq!(
            result["error"],
            "Search provider returned an unrecognized results page"
        );
        assert_eq!(
            result["page_structure"]["classification"],
            "organic_results"
        );
        assert_eq!(stop, None);
        assert_eq!(
            Engine::Google.incomplete_response_restriction(200, None, &reply.body),
            None
        );
    }

    #[test]
    fn google_malformed_input_is_not_verification() {
        let reply = BrokerResponse {
            status: 200,
            body: b"<body><div>\xff".to_vec(),
            location: None,
        };
        let (result, stop) = Engine::Google.result(&reply);
        assert_eq!(
            result["error"],
            "Search provider returned an unrecognized results page"
        );
        assert_eq!(result["page_structure"]["classification"], "unknown");
        assert_eq!(stop, None);
    }

    #[test]
    fn google_rendered_verification_stops_the_route() {
        let verification =
            include_str!("../tests/fixtures/web_search/google-rendered-verification.html");
        let results = include_str!("../tests/fixtures/web_search/google-lightpanda-organic.html");
        for (body, cards) in [
            (verification.to_owned(), 0),
            (format!("{verification}{results}"), 2),
        ] {
            let (result, stop) = Engine::Google.result(&BrokerResponse {
                status: 200,
                body: body.into_bytes(),
                location: None,
            });
            assert_eq!(stop, Some(ACCESS_CHALLENGE), "{result}");
            assert_eq!(result["error"], ACCESS_CHALLENGE);
            assert_eq!(result["page_structure"]["classification"], "verification");
            assert_eq!(result["page_structure"]["active_verification"], true);
            assert_eq!(result["page_structure"]["organic_cards"], cards);
            assert!(result.get("results").is_none());
        }
    }

    #[test]
    fn direct_search_bounds_escaped_results_in_model_history() {
        let mut body = String::from("<ol id='b_results'>");
        let title = "&quot;".repeat(200);
        let snippet = "\\".repeat(400);
        for n in 0..10 {
            body.push_str(&format!("<li class='b_algo'><h2><a href='https://docs.example.invalid/{n}'>{title}</a></h2><p class='b_lineclamp2'>{snippet}</p></li>"));
        }
        let result = response(Engine::Bing, 200, &body);
        let results = result["results"].as_array().unwrap();
        // Escaping these titles and snippets twice leaves room for one entry.
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["title"].as_str().unwrap().len(), 160);
        assert_eq!(results[0]["snippet"].as_str().unwrap().len(), 320);
        assert!(
            serde_json::to_string(&result["results"].to_string())
                .unwrap()
                .len()
                - 2
                <= MAX_SERIALIZED_RESULTS_BYTES
        );
    }

    #[test]
    fn google_bounds_results_in_model_history() {
        let mut body = String::from("<div id='search'>");
        let title = "&quot;".repeat(200);
        let snippet = "\\".repeat(400);
        for n in 0..10 {
            body.push_str(&format!("<div class='g'><a href='https://docs.example.invalid/{n}'><h3>{title}</h3></a><div class='VwiC3b'>{snippet}</div></div>"));
        }
        let result = response(Engine::Google, 200, &body);
        let results = result["results"].as_array().unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["title"].as_str().unwrap().len(), 160);
        assert_eq!(results[0]["snippet"].as_str().unwrap().len(), 320);
        assert!(
            serde_json::to_string(&result["results"].to_string())
                .unwrap()
                .len()
                - 2
                <= MAX_SERIALIZED_RESULTS_BYTES
        );
    }

    #[test]
    fn bing_search_keeps_later_results_after_oversized_entries() {
        let mut body = String::from("<ol id='b_results'>");
        let long_path = "x".repeat(MAX_URL_BYTES - "https://docs.example.invalid/0".len());
        let title = "&quot;".repeat(160);
        let snippet = "\\".repeat(320);
        for n in 0..MAX_RESULTS {
            body.push_str(&format!("<li class='b_algo'><h2><a href='https://docs.example.invalid/{n}{long_path}'>{title}</a></h2><p class='b_lineclamp2'>{snippet}</p></li>"));
        }
        body.push_str("<li class='b_algo'><h2><a href='https://docs.example.invalid/guide'>Widget guide</a></h2></li></ol>");

        let result = response(Engine::Bing, 200, &body);
        assert_eq!(
            result["results"],
            json!([{"title":"Widget guide","url":"https://docs.example.invalid/guide","snippet":""}])
        );
    }

    #[test]
    fn bing_search_keeps_a_shorter_result_for_the_same_url() {
        let url_prefix = "https://docs.example.invalid/";
        let fragment = "#guide";
        let path = "x".repeat(MAX_URL_BYTES - url_prefix.len() - fragment.len());
        let url = format!("{url_prefix}{path}");
        let title = "&quot;".repeat(160);
        let snippet = "\\".repeat(320);
        let body = format!(
            "<ol id='b_results'>
                <li class='b_algo'><h2><a href='{url}'>{title}</a></h2>
                    <p class='b_lineclamp2'>{snippet}</p></li>
                <li class='b_algo'><h2><a href='{url}{fragment}'>Widget guide</a></h2></li>
            </ol>"
        );

        let result = response(Engine::Bing, 200, &body);
        assert_eq!(
            result["results"],
            json!([{"title":"Widget guide","url":url,"snippet":""}])
        );
    }

    #[test]
    fn direct_search_distinguishes_empty_malformed_and_challenge_responses() {
        for (engine, empty, malformed, challenge) in [
            (
                Engine::Google,
                "<div id='topstuff'>Your search did not match any documents.</div>",
                "<div id='search'><div class='g'><h3>Unusable</h3></div></div>",
                "<form id='captcha-form' action='/sorry/index'>Provider text</form>",
            ),
            (
                Engine::Bing,
                "<ol id='b_results'><li class='b_no'>There are no results for this query.</li></ol>",
                "<ol id='b_results'><li class='b_algo'><h2>Unusable</h2></li></ol>",
                "<div id='b_captcha'>Provider text</div>",
            ),
            (
                Engine::DuckDuckGo,
                "<div id='links'><div class='result result--no-result'>No results found.</div></div>",
                "<div id='links'><div class='result'><a class='result__a'>Unusable</a></div></div>",
                "<form id='challenge-form' action='//duckduckgo.com/anomaly.js'>Provider text</form>",
            ),
        ] {
            let result = response(engine, 200, empty);
            assert_eq!(result["results"], json!([]), "{engine:?}: {result}");
            let result = response(engine, 200, malformed);
            assert_eq!(result["status"], "failed");
            assert!(result["error"].as_str().unwrap().contains("unrecognized"));
            let success = DIRECT_FIXTURES
                .iter()
                .find(|fixture| fixture.0 == engine)
                .unwrap()
                .2;
            let result = response(engine, 200, &format!("{challenge}{success}"));
            assert_eq!(result["status"], "failed");
            assert!(result["error"].as_str().unwrap().contains("challenge"));
            assert!(!result.to_string().contains("Provider text"));
        }
    }

    #[test]
    fn direct_search_distinguishes_http_failures_without_returning_the_body() {
        for (status, reason) in [
            (302, "redirect"),
            (403, "denied access"),
            (429, "rate limit"),
            (503, "service availability"),
        ] {
            let (result, stop) = Engine::Google.result(&BrokerResponse {
                status,
                body: b"Provider text".to_vec(),
                location: None,
            });
            assert_eq!(result["status"], "failed");
            assert_eq!(result["http_status"], status);
            assert!(result["error"].as_str().unwrap().contains(reason));
            assert!(!result.to_string().contains("Provider text"));
            assert_eq!(stop.is_some(), matches!(status, 403 | 429));
        }
    }

    #[test]
    fn google_recognizes_the_javascript_interstitial() {
        for body in [
            r#"<!doctype html><head><title>Google Search</title><noscript>
            <meta content="0;url=/httpservice/retry/enablejs?sei=fixture" http-equiv="refresh">
            </noscript></head><body>Provider text</body>"#,
            "<body><noscript><META http-equiv='Refresh' content='0; URL = /httpservice/retry/enablejs?sei=fixture'></noscript></body>",
        ] {
            let result = response(Engine::Google, 200, body);
            assert_eq!(result["status"], "failed");
            assert_eq!(result["error"], ACCESS_CHALLENGE);
            assert_eq!(result["page_structure"]["classification"], "verification");
            let prefix = [body.as_bytes(), b"\xc3"].concat();
            assert_eq!(
                Engine::Google.incomplete_response_restriction(200, None, &prefix),
                Some(ACCESS_CHALLENGE)
            );
        }
    }

    #[test]
    fn google_ignores_commented_out_refresh_markup() {
        let body = r#"<head><noscript>
            <!-- <meta content="0;url=/httpservice/retry/enablejs?sei=fixture" http-equiv="refresh"> -->
            </noscript></head><body><div id='search'><div class='g'>
            <a href='https://docs.example.invalid/reference'><h3>Widget API</h3></a>
            </div></div></body>"#;
        assert_eq!(
            response(Engine::Google, 200, body)["results"],
            json!([{"url":"https://docs.example.invalid/reference","title":"Widget API","snippet":""}])
        );
    }

    #[test]
    fn google_distinguishes_challenge_redirects_without_exposing_the_location() {
        for (url, error) in [
            (
                "https://www.google.com/sorry/index?continue=fixture",
                ACCESS_CHALLENGE,
            ),
            (
                "https://www.google.com/httpservice/retry/enablejs?sei=fixture",
                ACCESS_CHALLENGE,
            ),
            (
                "https://consent.google.com/m?continue=fixture",
                ACCESS_CHALLENGE,
            ),
            (
                "https://example.invalid/sorry/index",
                "Search provider returned an unexpected redirect",
            ),
        ] {
            let (result, stop_reason) = Engine::Google.result(&BrokerResponse {
                status: 302,
                body: b"Provider text".to_vec(),
                location: Some(Fetch::parse(url).unwrap()),
            });
            assert_eq!(
                result,
                json!({"status":"failed","executed":true,"http_status":302,"error":error}),
                "{url}"
            );
            assert_eq!(stop_reason, (error == ACCESS_CHALLENGE).then_some(error));
        }
    }

    #[test]
    fn returns_only_bounded_deduplicated_http_results() {
        let mut items = vec![
            json!({"url":"file:///etc/hosts","title":"bad"}),
            json!({"url":"https://secret@docs.test/","title":"bad"}),
            json!({"url":"https://docs.test/".to_owned() + &"x".repeat(MAX_URL_BYTES),"title":"bad"}),
            json!({"url":"https://docs.test/#method","title":"Official docs","content":"Read\n the API","auto_approved":true}),
            json!({"url":"https://docs.test/#another","title":"Duplicate"}),
        ];
        items.extend((0..10).map(|n| {
            json!({"url":format!("https://docs.test/page/{n}"),
                   "title":"é".repeat(200),"content":"文".repeat(200)})
        }));
        let body = json!({"results":items,"unresponsive_engines":[["one","timeout"]]}).to_string();
        let (res, _) = Engine::Searxng.result(&BrokerResponse {
            status: 200,
            body: body.into_bytes(),
            location: None,
        });
        let results = res["results"].as_array().unwrap();
        assert_eq!(results.len(), MAX_RESULTS);
        assert_eq!(
            results[0],
            json!({"title":"Official docs","url":"https://docs.test/","snippet":"Read the API"})
        );
        assert_eq!(results[1]["title"].as_str().unwrap().len(), 160);
        assert_eq!(results[1]["snippet"].as_str().unwrap().len(), 318);
        assert_eq!(res["untrusted"], true);
        assert_eq!(res["engines_unavailable"], true);
    }

    #[test]
    fn errors_never_echo_the_provider_body_or_redirect() {
        for (status, body) in [
            (200, b"<html>secret</html>".as_slice()),
            (200, br#"{"result":"secret"}"#),
            (403, b"secret"),
            (302, b"secret"),
        ] {
            let (res, _) = Engine::Searxng.result(&BrokerResponse {
                status,
                body: body.to_vec(),
                location: Some(Fetch::parse("https://docs.test/secret").unwrap()),
            });
            assert_eq!(res["status"], "failed");
            assert_eq!(res["http_status"], status);
            assert!(!res.to_string().contains("secret"));
        }
    }
}
