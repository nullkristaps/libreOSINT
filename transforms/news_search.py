"""News articles about a query, grouped under a "News · <query>" branch. Uses official news APIs only.

With a Brave Search API key (Settings > API keys > BRAVE_SEARCH_API_KEY) it uses the Brave News Search API.
Without one it uses the free GDELT DOC 2.0 API (gdeltproject.org), which indexes news worldwide in many
languages and asks clients to send at most one request every 5 seconds.
Run it on the News branch itself to add more articles to that branch.
"""

from __future__ import annotations

import time
import urllib.parse
from datetime import datetime, timezone
from typing import Dict, List, Optional, Tuple

from osint_transform import Transform, TransformError, collection_name, http_request, main, search_query
from web_search import BRAVE_KEY, brave_error, strip_tags

GDELT_ENDPOINT = "https://api.gdeltproject.org/api/v2/doc/doc"
BRAVE_NEWS_ENDPOINT = "https://api.search.brave.com/res/v1/news/search"
NEWS = "News"
MAX_RESULTS = 25
GDELT_RETRY_WAIT_S = 6.0  # GDELT asks for one request every 5 seconds and answers 429 when busy


def article(url: object, title: object, snippet: object = "", published: str = "", outlet: object = "") -> Optional[Dict[str, str]]:
    if not isinstance(url, str) or not url.startswith(("http://", "https://")):
        return None
    return {
        "url": url,
        "title": strip_tags(title if isinstance(title, str) else ""),
        "snippet": strip_tags(snippet if isinstance(snippet, str) else ""),
        "published": published,
        "outlet": outlet if isinstance(outlet, str) else "",
    }


def dedupe(items: List[Optional[Dict[str, str]]]) -> List[Dict[str, str]]:
    seen, out = set(), []
    for a in items:
        if a and a["url"] not in seen:
            seen.add(a["url"])
            out.append(a)
    return out[:MAX_RESULTS]


def gdelt_query(query: str) -> str:
    """Search for the query as a phrase. Queries that already use quotes or GDELT operators are passed through."""
    query = " ".join(query.split())
    if '"' in query or ":" in query or "(" in query:
        return query
    return f'"{query}"'


def gdelt_date(raw: object) -> str:
    """GDELT dates look like 20261031T101500Z."""
    try:
        dt = datetime.strptime(str(raw), "%Y%m%dT%H%M%SZ").replace(tzinfo=timezone.utc)
    except ValueError:
        return ""
    return dt.strftime("%Y-%m-%dT%H:%M:%SZ")


def parse_gdelt(doc: Dict) -> List[Dict[str, str]]:
    return dedupe(
        [article(a.get("url"), a.get("title"), "", gdelt_date(a.get("seendate")), a.get("domain")) for a in doc.get("articles") or [] if isinstance(a, dict)]
    )


def search_gdelt(query: str, wait_s: float = GDELT_RETRY_WAIT_S) -> List[Dict[str, str]]:
    params = {"query": gdelt_query(query), "mode": "ArtList", "format": "json", "maxrecords": MAX_RESULTS, "sort": "DateDesc"}
    url = GDELT_ENDPOINT + "?" + urllib.parse.urlencode(params)
    resp = http_request(url, headers={"Accept": "application/json"}, timeout=20)
    if resp.status == 429:  # wait as GDELT asks, then try once more
        time.sleep(wait_s)
        resp = http_request(url, headers={"Accept": "application/json"}, timeout=20)
    if resp.status == 429:
        raise TransformError("GDELT is busy (it allows one request every 5 seconds); try again in a moment")
    if resp.status != 200:
        raise TransformError(f"GDELT news search failed: HTTP {resp.status}")
    if not resp.body.strip():
        return []  # GDELT answers an empty body when nothing matches
    try:
        doc = resp.json()
    except (TransformError, ValueError):
        # Errors (query too short, rate limit, bad syntax) come back as plain text with status 200.
        message = " ".join(resp.text().split())[:200]
        raise TransformError(f"GDELT news search: {message or 'unexpected response'}")
    return parse_gdelt(doc) if isinstance(doc, dict) else []


def brave_date(raw: object) -> str:
    """Brave's page_age is an ISO timestamp without a time zone, e.g. 2026-10-31T08:15:00."""
    try:
        dt = datetime.fromisoformat(str(raw).replace("Z", "+00:00"))
    except ValueError:
        return ""
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=timezone.utc)
    return dt.astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def parse_brave_news(doc: Dict) -> List[Dict[str, str]]:
    items = []
    for r in doc.get("results") or []:
        if isinstance(r, dict):
            outlet = (r.get("meta_url") or {}).get("hostname") if isinstance(r.get("meta_url"), dict) else ""
            items.append(article(r.get("url"), r.get("title"), r.get("description"), brave_date(r.get("page_age")), outlet))
    return dedupe(items)


def search_brave_news(query: str, key: str) -> List[Dict[str, str]]:
    url = BRAVE_NEWS_ENDPOINT + "?" + urllib.parse.urlencode({"q": query, "count": MAX_RESULTS})
    resp = http_request(url, headers={"Accept": "application/json", "X-Subscription-Token": key}, timeout=20)
    if resp.status != 200:
        raise TransformError(brave_error(resp.status))
    doc = resp.json()
    if not isinstance(doc, dict):
        raise TransformError("Brave News Search API returned an unexpected response")
    return parse_brave_news(doc)


def search(t: Transform, query: str) -> Tuple[List[Dict[str, str]], str]:
    key = t.api_key(BRAVE_KEY)
    if key:
        try:
            return search_brave_news(query, key), "brave-news-api"
        except TransformError as err:
            t.log(f"Brave News Search API: {err}; using GDELT instead", "warn")
    return search_gdelt(query, GDELT_RETRY_WAIT_S), "gdelt"


def handle(t: Transform) -> None:
    query = search_query(t)
    if not query:
        raise TransformError("empty search query")
    t.log(f"searching news: {query}")
    articles, provider = search(t, query)
    t.log(f"{len(articles)} article(s) from {provider}")
    t.data["provider"] = provider
    t.data["query"] = query
    t.data["results"] = articles
    if not articles:
        return
    if t.entity_type == "Collection":
        branch = t.INPUT  # run on a branch: add to it
    else:
        branch = t.add_entity("Collection", collection_name(NEWS, query), {"category": NEWS, "query": query})
        t.link(t.INPUT, branch, "has_results")
    for a in articles:
        props = {"title": a["title"], "search_query": query, "category": NEWS}
        for field in ("snippet", "published", "outlet"):
            if a[field]:
                props[field] = a[field]
        ref = t.add_entity("URL", a["url"], props)
        t.link(branch, ref, "contains")


if __name__ == "__main__":
    main(handle)
