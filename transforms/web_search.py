"""Free-text web search through official search APIs. Never scrapes search-engine result pages.

With a Brave Search API key (Settings > API keys > BRAVE_SEARCH_API_KEY) it returns full web results
from the Brave Search API. Without one, or if Brave is unavailable, it uses two free official APIs
instead (DuckDuckGo Instant Answer and Wikipedia search), which return fewer, encyclopedic results.
The entity value is the search query (any entity type).
"""

from __future__ import annotations

import html
import re
import urllib.parse
from typing import Dict, List, Optional, Tuple

from osint_transform import Transform, TransformError, collection_name, http_request, main, search_query

BRAVE_ENDPOINT = "https://api.search.brave.com/res/v1/web/search"
BRAVE_KEY = "BRAVE_SEARCH_API_KEY"
MAX_RESULTS = 10
# Results are grouped into branches (Collection entities) so a search doesn't fan out into a wall of links.
# A category with fewer results than this links straight to the searched entity.
MIN_GROUP = 2
SITE_PAGES = "Site pages"
APPS = "Apps"
SOCIAL = "Social & video"
REFERENCE = "Reference"
OTHER = "Other sites"
APP_HOSTS = (
    "play.google.com", "apps.apple.com", "itunes.apple.com", "apps.microsoft.com", "chromewebstore.google.com",
    "chrome.google.com", "addons.mozilla.org", "f-droid.org", "appgallery.huawei.com", "galaxystore.samsung.com",
)
SOCIAL_HOSTS = (
    "youtube.com", "youtu.be", "facebook.com", "fb.com", "instagram.com", "x.com", "twitter.com", "tiktok.com",
    "linkedin.com", "reddit.com", "vk.com", "t.me", "telegram.me", "threads.net", "pinterest.com", "twitch.tv",
    "vimeo.com", "dailymotion.com", "medium.com", "tumblr.com", "bsky.app", "mastodon.social", "github.com",
    "gitlab.com", "soundcloud.com", "spotify.com", "discord.com", "discord.gg", "snapchat.com", "draugiem.lv",
)
REFERENCE_HOSTS = ("wikipedia.org", "wikidata.org", "wikimedia.org", "britannica.com")


def strip_tags(text: str) -> str:
    """Brave and Wikipedia mark matches with HTML tags; return plain text."""
    return " ".join(html.unescape(re.sub(r"<[^>]+>", "", text or "")).split())


def brave_error(status: int) -> str:
    if status in (401, 403):
        return f"the Brave Search API key was rejected (HTTP {status}); check it in Settings > API keys"
    if status == 429:
        return "Brave Search API rate limit or monthly quota reached (HTTP 429)"
    return f"Brave Search API answered HTTP {status}"


def parse_brave(doc: Dict) -> List[Dict[str, str]]:
    out = []
    for hit in ((doc.get("web") or {}).get("results")) or []:
        url = hit.get("url") or ""
        if isinstance(url, str) and url.startswith(("http://", "https://")):
            out.append({"url": url, "title": strip_tags(hit.get("title") or url), "snippet": strip_tags(hit.get("description") or "")})
    return dedupe(out)


def search_brave(query: str, key: str) -> List[Dict[str, str]]:
    url = BRAVE_ENDPOINT + "?" + urllib.parse.urlencode({"q": query, "count": MAX_RESULTS})
    resp = http_request(url, headers={"Accept": "application/json", "X-Subscription-Token": key}, timeout=20)
    if resp.status != 200:
        raise TransformError(brave_error(resp.status))
    doc = resp.json()
    if not isinstance(doc, dict):
        raise TransformError("Brave Search API returned an unexpected response")
    return parse_brave(doc)


def parse_instant_answer(doc: Dict) -> List[Dict[str, str]]:
    out: List[Dict[str, str]] = []
    if doc.get("AbstractURL") and doc.get("AbstractText"):
        out.append({"url": doc["AbstractURL"], "title": doc.get("Heading") or doc["AbstractURL"], "snippet": doc["AbstractText"]})
    if doc.get("OfficialWebsite"):
        out.append({"url": doc["OfficialWebsite"], "title": "Official website", "snippet": ""})
    for info in (doc.get("Infobox") or {}).get("content") or []:
        if info.get("data_type") == "official_website" and isinstance(info.get("value"), str):
            out.append({"url": info["value"], "title": "Official website", "snippet": ""})
    for topic in doc.get("RelatedTopics") or []:
        for item in topic.get("Topics", [topic]):
            if item.get("FirstURL") and item.get("Text") and "duckduckgo.com/" not in item["FirstURL"]:
                out.append({"url": item["FirstURL"], "title": item["Text"][:120], "snippet": item["Text"]})
    return out


def parse_wikipedia(doc: Dict) -> List[Dict[str, str]]:
    out = []
    for hit in ((doc.get("query") or {}).get("search")) or []:
        title = hit.get("title", "")
        snippet = strip_tags(hit.get("snippet", ""))
        url = "https://en.wikipedia.org/wiki/" + urllib.parse.quote(title.replace(" ", "_"))
        out.append({"url": url, "title": title, "snippet": snippet})
    return out


def dedupe(results: List[Dict[str, str]]) -> List[Dict[str, str]]:
    seen, out = set(), []
    for r in results:
        if r["url"] not in seen:
            seen.add(r["url"])
            out.append(r)
    return out[:MAX_RESULTS]


def search_fallback(t: Transform, query: str) -> List[Dict[str, str]]:
    sources = (
        ("DuckDuckGo Instant Answer", "https://api.duckduckgo.com/?" + urllib.parse.urlencode({"q": query, "format": "json", "no_html": 1}), parse_instant_answer),
        (
            "Wikipedia",
            "https://en.wikipedia.org/w/api.php?"
            + urllib.parse.urlencode({"action": "query", "list": "search", "srsearch": query, "format": "json", "srlimit": 5}),
            parse_wikipedia,
        ),
    )
    results: List[Dict[str, str]] = []
    failed = []
    for name, url, parse in sources:
        try:
            resp = http_request(url, timeout=15)
            if resp.status != 200:
                raise TransformError(f"HTTP {resp.status}")
            doc = resp.json() if resp.body.strip() else {}
            if isinstance(doc, dict):
                results += parse(doc)
        except TransformError as err:  # one source down: still use the other
            t.log(f"{name}: {err}", "warn")
            failed.append(name)
    if len(failed) == len(sources):
        raise TransformError("web search is unavailable: the DuckDuckGo Instant Answer and Wikipedia APIs both failed")
    return dedupe(results)


def _host(url: str) -> str:
    try:
        host = (urllib.parse.urlsplit(url).hostname or "").lower().rstrip(".")
    except ValueError:
        return ""
    return host[4:] if host.startswith("www.") else host


def _under(host: str, domains) -> bool:
    return any(host == d or host.endswith("." + d) for d in domains)


def site_of(t: Transform) -> Optional[str]:
    """The searched entity's own site, so its pages can be told apart from third-party mentions."""
    if t.entity_type in ("Domain", "Subdomain"):
        host = t.value.strip().lower().rstrip(".")
    elif t.entity_type == "URL":
        host = _host(t.value)
    elif t.entity_type == "Email" and "@" in t.value:
        host = t.value.rsplit("@", 1)[1].strip().lower()
    else:
        return None
    host = host[4:] if host.startswith("www.") else host
    return host or None


def category(url: str, site: Optional[str]) -> str:
    host = _host(url)
    if site and _under(host, (site,)):
        return SITE_PAGES
    if _under(host, APP_HOSTS):
        return APPS
    if _under(host, SOCIAL_HOSTS):
        return SOCIAL
    if _under(host, REFERENCE_HOSTS):
        return REFERENCE
    return OTHER


def add_results(t: Transform, query: str, results: List[Dict[str, str]]) -> None:
    """Add result URLs, grouped by category under Collection branches."""
    if t.entity_type == "Collection":
        # Searching from a branch adds to that branch instead of nesting another level.
        for r in results:
            ref = t.add_entity("URL", r["url"], {"title": r["title"], "snippet": r["snippet"], "search_query": query})
            t.link(t.INPUT, ref, "contains")
        return
    site = site_of(t)
    groups: Dict[str, List[Dict[str, str]]] = {}
    for r in results:
        groups.setdefault(category(r["url"], site), []).append(r)
    for cat, items in groups.items():
        parent, label = t.INPUT, "mentioned_in"
        if len(items) >= MIN_GROUP:
            parent = t.add_entity(
                "Collection", collection_name(cat, query), {"category": cat, "query": query, "results": len(items)}
            )
            t.link(t.INPUT, parent, "has_results")
            label = "contains"
        for r in items:
            ref = t.add_entity("URL", r["url"], {"title": r["title"], "snippet": r["snippet"], "search_query": query, "category": cat})
            t.link(parent, ref, label)


def search(t: Transform, query: str) -> Tuple[List[Dict[str, str]], str, Optional[str]]:
    """Returns (results, provider, note). The note explains why results are limited, if they are."""
    key = t.api_key(BRAVE_KEY)
    if key:
        try:
            return search_brave(query, key), "brave-search-api", None
        except TransformError as err:
            t.log(f"Brave Search API: {err}; falling back to Instant Answer + Wikipedia", "warn")
            why = f"The Brave Search API failed ({err})"
    else:
        why = f"No Brave Search API key is stored (Settings > API keys > {BRAVE_KEY})"
    note = (
        f"{why}, so only encyclopedic sources were searched. "
        "An empty or short result list is NOT evidence that nothing exists online."
    )
    return search_fallback(t, query), "duckduckgo-instant-answer+wikipedia", note


def handle(t: Transform) -> None:
    query = search_query(t)
    if not query:
        raise TransformError("empty search query")
    t.log(f"searching: {query}")
    results, provider, note = search(t, query)
    t.data["provider"] = provider
    t.data["limited"] = note is not None
    if note:
        t.data["note"] = note
        t.log(note, "warn")
    t.log(f"{len(results)} result(s)")
    add_results(t, query, results)
    t.data["query"] = query
    t.data["results"] = results


if __name__ == "__main__":
    main(handle)
