//! Search request construction and normalization of untrusted result fields.
use crate::network::{BrokerResponse, Fetch};
use scraper::{Html, Selector};
use serde_json::{Value, json};
use std::{borrow::Cow, collections::HashSet, str::FromStr};

mod bing;
mod duckduckgo;
mod google;

const MAX_RESULTS: usize = 5;
const MAX_URL_BYTES: usize = 1024;
// Leave room in the default session context for the selected page and a reply.
const MAX_SERIALIZED_RESULTS_BYTES: usize = 2560;
const WIBY_HOME: &str = "https://wiby.me/";
const WIBY_ENDPOINT: &str = "https://wiby.me/json/";

pub(crate) const SEARXNG_UNCONFIGURED: &str =
    "Web search is disabled. Set COGNIX_SEARXNG_URL to a SearXNG search endpoint";
pub(crate) const ACCESS_DENIED: &str = "Search provider denied access";
pub(crate) const RATE_LIMITED: &str = "Search provider rate limit reached";
const UPSTREAM_UNAVAILABLE: &str =
    "SearXNG returned no results and some upstream engines were unavailable";
const AMBIGUOUS_UPSTREAM_FAILURE: &str = "Some SearXNG upstream engines were unavailable";

pub(crate) fn is_access_denial(status: u16) -> bool {
    matches!(status, 401 | 403 | 451)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Engine {
    #[default]
    Searxng,
    Google,
    Bing,
    DuckDuckGo,
    Wiby,
}

impl FromStr for Engine {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "searxng" => Ok(Self::Searxng),
            "google" => Ok(Self::Google),
            "bing" => Ok(Self::Bing),
            "duckduckgo" => Ok(Self::DuckDuckGo),
            "wiby" => Ok(Self::Wiby),
            _ => Err("Search engine must be searxng, google, bing, duckduckgo or wiby"),
        }
    }
}

impl Engine {
    pub(crate) fn direct_restriction(self) -> Option<&'static str> {
        match self {
            Self::Searxng | Self::Wiby => None,
            Self::Google => Some(
                "Direct Google search is disabled. Automated access to its results page requires permission",
            ),
            Self::Bing => {
                Some("Direct Bing search is disabled. Its results page disallows automated access")
            }
            Self::DuckDuckGo => Some(
                "Direct DuckDuckGo search is disabled. Its HTML endpoint presented an access challenge and permission to reuse results is unconfirmed",
            ),
        }
    }

    pub(crate) fn endpoint(self, endpoint: Option<&str>) -> Result<Fetch, String> {
        let default = match self {
            Self::Searxng => None,
            Self::Google => Some(google::ENDPOINT),
            Self::Bing => Some(bing::ENDPOINT),
            Self::DuckDuckGo => Some(duckduckgo::ENDPOINT),
            Self::Wiby => Some(WIBY_ENDPOINT),
        };
        let endpoint = endpoint.or(default).ok_or(SEARXNG_UNCONFIGURED)?;
        Fetch::parse(endpoint).map_err(|error| match self {
            Self::Searxng => format!("Invalid COGNIX_SEARXNG_URL: {error}"),
            _ => error,
        })
    }

    pub(crate) fn request(self, endpoint: Option<&str>, query: &str) -> Result<Fetch, String> {
        let fetch = self.endpoint(endpoint)?;
        let extra_params: &[_] = match self {
            // SearXNG localizes upstream errors using its UI locale.
            Self::Searxng => &[("format", "json"), ("locale", "en")],
            Self::Google => &[("hl", "en")],
            _ => &[],
        };
        let mut pairs = vec![("q", query)];
        pairs.extend_from_slice(extra_params);
        fetch.with_query_pairs(&pairs).ok_or_else(|| match self {
            Self::Searxng => {
                "COGNIX_SEARXNG_URL must be a search endpoint without query parameters".into()
            }
            _ => "Search endpoint must not contain query parameters".into(),
        })
    }

    pub(crate) fn result(self, reply: BrokerResponse) -> (Value, Option<&'static str>) {
        let mut restriction = None;
        let mut parse = || -> Result<Value, &'static str> {
            match reply.status {
                200..=299 => (),
                status if is_access_denial(status) => return Err(ACCESS_DENIED),
                429 => return Err(RATE_LIMITED),
                300..=399 => return Err("Search provider returned an unexpected redirect"),
                _ => {
                    return Err(
                        "Search provider did not return results. Check endpoint and service availability",
                    );
                }
            }
            let (results, engines_unavailable) = match self {
                Self::Searxng => {
                    let response = SearxngResponse::parse(&reply.body)?;
                    restriction = response.follow_up_block;
                    response.normalize()?
                }
                Self::Google => (google::parse(&reply.body)?, false),
                Self::Bing => (bing::parse(&reply.body)?, false),
                Self::DuckDuckGo => (duckduckgo::parse(&reply.body)?, false),
                Self::Wiby => (parse_wiby(&reply.body)?, false),
            };
            let mut output = json!({"executed":true,"untrusted":true,"http_status":reply.status,
                "results":results,"engines_unavailable":engines_unavailable});
            if self == Self::Wiby {
                output["attribution_url"] = json!(WIBY_HOME);
            }
            Ok(output)
        };
        let output = parse().unwrap_or_else(|message| {
            json!({"status":"failed","executed":true,"http_status":reply.status,"error":message})
        });
        (output, restriction)
    }
}

pub(crate) struct SearxngResponse {
    items: Vec<Value>,
    engines_unavailable: bool,
    follow_up_block: Option<&'static str>,
}

impl SearxngResponse {
    pub(crate) fn get_follow_up_block(status: u16, body: &[u8]) -> Option<&'static str> {
        if (200..300).contains(&status) {
            Self::parse(body).ok()?.follow_up_block
        } else {
            None
        }
    }

    fn parse(body: &[u8]) -> Result<Self, &'static str> {
        let mut payload: Value = serde_json::from_slice(body)
            .map_err(|_| "SearXNG did not return valid JSON. Check that JSON search is enabled")?;
        let Some(Value::Array(items)) = payload.get_mut("results").map(Value::take) else {
            return Err("SearXNG response is missing its results array");
        };
        let unavailable = payload["unresponsive_engines"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        let mut ambiguous = false;
        let restriction = unavailable.iter().find_map(|pair| {
            let [engine, reason] = pair.as_array()?.as_slice() else {
                return None;
            };
            engine.as_str()?;
            let reason = reason.as_str()?.trim();
            // SearXNG's webutils.py localizes the reason and suspension prefix
            // before serializing the pair. Match exact labels from its catalogs.
            let reason = match reason.split_once(':') {
                Some((prefix, detail))
                    if matches!(prefix.trim(), "Suspended" | "Suspendu" | "Suspendido") =>
                {
                    detail.trim()
                }
                _ => reason,
            };
            match reason {
                "timeout" | "délai dépassé" | "expirado" => None,
                "too many requests" | "trop de requêtes" => {
                    Some("SearXNG upstream search engine rate limit reached")
                }
                "access denied" | "accès refusé" => {
                    Some("SearXNG upstream search engine denied access")
                }
                "CAPTCHA" => Some("SearXNG upstream search engine returned an access challenge"),
                _ => {
                    ambiguous = true;
                    None
                }
            }
        });
        Ok(Self {
            items,
            engines_unavailable: !unavailable.is_empty(),
            follow_up_block: restriction.or(ambiguous.then_some(AMBIGUOUS_UPSTREAM_FAILURE)),
        })
    }

    fn normalize(self) -> Result<(Vec<Value>, bool), &'static str> {
        let results = normalize(self.items.iter().filter_map(|item| {
            Some((
                item["title"].as_str().unwrap_or_default(),
                item["url"].as_str()?,
                item["content"].as_str().unwrap_or_default(),
            ))
        }))
        .unwrap_or_default();
        if results.is_empty() && self.engines_unavailable {
            return Err(match self.follow_up_block {
                None | Some(AMBIGUOUS_UPSTREAM_FAILURE) => UPSTREAM_UNAVAILABLE,
                Some(restriction) => restriction,
            });
        }
        Ok((results, self.engines_unavailable))
    }
}

fn parse_wiby(body: &[u8]) -> Result<Vec<Value>, &'static str> {
    let items: Vec<Value> =
        serde_json::from_slice(body).map_err(|_| "Wiby did not return a JSON results array")?;
    if items.is_empty() {
        return Ok(Vec::new());
    }
    normalize(items.iter().filter_map(|item| {
        Some((
            item["Title"].as_str().unwrap_or_default(),
            item["URL"].as_str()?,
            item["Snippet"]
                .as_str()
                .filter(|snippet| !snippet.trim().is_empty())
                .or_else(|| item["Description"].as_str())
                .unwrap_or_default(),
        ))
    }))
    .ok_or("Wiby returned no valid result URLs")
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

impl Markup {
    fn parse(
        &self,
        body: &[u8],
        destination: impl Fn(&str) -> Option<Cow<'_, str>>,
    ) -> Result<Vec<Value>, &'static str> {
        let malformed = "Search provider returned an unrecognized results page";
        let page = Html::parse_document(std::str::from_utf8(body).map_err(|_| malformed)?);
        let selector = |pattern| Selector::parse(pattern).expect("fixed search selector");
        if page.select(&selector(self.challenge)).next().is_some() {
            return Err("Search provider returned an access challenge");
        }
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
        .ok_or(malformed)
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
            .result(BrokerResponse {
                status,
                body: body.as_bytes().to_vec(),
                location: None,
            })
            .0
    }

    #[test]
    fn direct_search_encodes_the_query_for_one_fixed_destination() {
        for (engine, endpoint, extra) in [
            (Engine::Google, google::ENDPOINT, "&hl=en"),
            (Engine::Bing, bing::ENDPOINT, ""),
            (Engine::DuckDuckGo, duckduckgo::ENDPOINT, ""),
            (Engine::Wiby, WIBY_ENDPOINT, ""),
        ] {
            let query = "Rust & C++ #réf";
            assert_eq!(
                engine.request(None, query).unwrap().url(),
                format!("{endpoint}?q=Rust+%26+C%2B%2B+%23r%C3%A9f{extra}")
            );
        }
    }

    #[test]
    fn wiby_distinguishes_empty_results_from_unusable_responses() {
        let result = response(Engine::Wiby, 200, "[]");
        assert_eq!(result["results"], json!([]));
        assert_eq!(result["attribution_url"], WIBY_HOME);
        assert_eq!(
            response(Engine::Wiby, 200, "<html>provider text</html>")["error"],
            "Wiby did not return a JSON results array"
        );
        assert_eq!(
            response(Engine::Wiby, 200, r#"[{"URL":"file:///etc/hosts"}]"#)["error"],
            "Wiby returned no valid result URLs"
        );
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
            let result = response(Engine::Google, status, "Provider text");
            assert_eq!(result["status"], "failed");
            assert_eq!(result["http_status"], status);
            assert!(result["error"].as_str().unwrap().contains(reason));
            assert!(!result.to_string().contains("Provider text"));
        }
    }

    #[test]
    fn searxng_distinguishes_upstream_errors_from_empty_results() {
        let reply = response(
            Engine::Searxng,
            200,
            r#"{"results":[],"unresponsive_engines":[]}"#,
        );
        assert_eq!(reply["results"], json!([]));
        assert_eq!(reply["engines_unavailable"], false);

        for (reason, message, blocks_retries) in [
            ("access denied", "denied access", true),
            ("Suspended: CAPTCHA", "access challenge", true),
            ("timeout", "were unavailable", false),
            ("délai dépassé", "were unavailable", false),
            ("Suspendu : délai dépassé", "were unavailable", false),
            ("unknown: timeout", "were unavailable", true),
            ("Suspendido: expirado por límite", "were unavailable", true),
            ("untrusted error text", "were unavailable", true),
        ] {
            let body =
                json!({"results":[],"unresponsive_engines":[["untrusted engine name",reason]]});
            let (reply, block) = Engine::Searxng.result(BrokerResponse {
                status: 200,
                body: body.to_string().into_bytes(),
                location: None,
            });
            assert_eq!(reply["status"], "failed");
            assert_eq!(reply["results"], Value::Null);
            assert!(
                reply["error"].as_str().unwrap().contains(message),
                "{reply}"
            );
            assert_eq!(block.is_some(), blocks_retries, "{reason}");
            assert!(!reply.to_string().contains("untrusted"));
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
        let body = json!({"results":items,"unresponsive_engines":[
            ["one","unknown localized failure"], ["two","Suspendido: expirado"],
            ["three","Suspended: too many requests"]
        ]})
        .to_string();
        let (res, block) = Engine::Searxng.result(BrokerResponse {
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
        assert_eq!(
            block,
            Some("SearXNG upstream search engine rate limit reached")
        );
    }

    #[test]
    fn errors_never_echo_the_provider_body_or_redirect() {
        for (status, body) in [
            (200, b"<html>secret</html>".as_slice()),
            (200, br#"["secret"]"#),
            (200, br#"{"result":"secret"}"#),
            (403, b"secret"),
            (302, b"secret"),
        ] {
            let (res, _) = Engine::Searxng.result(BrokerResponse {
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
