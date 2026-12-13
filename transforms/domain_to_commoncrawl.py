"""Domain -> URLs captured by Common Crawl, plus the subdomains they reveal. No API key required.

Queries the Common Crawl URL index (index.commoncrawl.org), the official, free CDX API for its monthly web
crawls. Each crawl has its own index, so by default only the latest few crawls are checked
(`params.crawls`, 1-12). Requests are made one at a time; when the index is busy (it often answers 503)
the transform waits and retries once, then skips that crawl.

URLs are grouped into branches: files and documents, login and admin pages, API endpoints, and other
pages. Only URLs that answered 2xx, 3xx, 401 or 403 are kept: the others did not exist when crawled.
Results are leads: an empty result means "not in the crawls checked", not "nothing exists".
"""

from __future__ import annotations

import json
import time
import urllib.parse
from datetime import datetime, timezone
from typing import Dict, List, Optional, Tuple

from domain_to_crtsh import HOSTNAME
from osint_transform import Transform, TransformError, collection_name, http_request, main

COLLINFO_URL = "https://index.commoncrawl.org/collinfo.json"
SOURCE = "Common Crawl"
DEFAULT_CRAWLS = 3
MAX_CRAWLS = 12
PER_CRAWL_LIMIT = 1000  # index lines per crawl; the index returns them in URL order
MAX_URLS = 150  # URL entities added to the graph; counts in `data` cover everything found
MAX_SUBDOMAINS = 200
RETRY_WAIT_S = 5.0
PAUSE_S = 1.0  # between crawls, to stay polite to a shared free service
KEEP_STATUS = {"401", "403"}

FILES = "Files & documents"
LOGIN = "Login & admin"
API = "API endpoints"
PAGES = "Other pages"
CATEGORY_ORDER = (FILES, LOGIN, API, PAGES)  # most interesting first, so the URL cap keeps them

FILE_EXTENSIONS = {
    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "rtf", "csv", "txt", "md",
    "zip", "rar", "7z", "tar", "gz", "tgz", "bz2", "sql", "db", "sqlite", "bak", "old", "backup",
    "log", "conf", "config", "cfg", "ini", "env", "yml", "yaml", "xml", "json", "key", "pem", "crt",
}
LOGIN_WORDS = (
    "login", "log-in", "signin", "sign-in", "logon", "admin", "wp-admin", "wp-login", "administrator",
    "dashboard", "cpanel", "webmail", "auth", "sso", "oauth", "account", "portal", "phpmyadmin", "manager",
)
API_WORDS = ("api", "graphql", "swagger", "openapi", "rest", "rpc", "wsdl", "soap")


def iso(ts: object) -> str:
    """Common Crawl timestamps look like 20261106131331."""
    try:
        return datetime.strptime(str(ts), "%Y%m%d%H%M%S").replace(tzinfo=timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    except ValueError:
        return ""


def wait_and_retry(fetch, wait_s: float):
    resp = fetch()
    if resp.status in (429, 502, 503, 504):
        time.sleep(wait_s)
        resp = fetch()
    return resp


def latest_crawls(count: int, wait_s: float = RETRY_WAIT_S) -> List[str]:
    resp = wait_and_retry(lambda: http_request(COLLINFO_URL, headers={"Accept": "application/json"}, timeout=30), wait_s)
    if resp.status != 200:
        raise TransformError(f"Common Crawl index is unavailable (HTTP {resp.status}); try again later")
    crawls = resp.json()
    if not isinstance(crawls, list):
        raise TransformError("Common Crawl returned an unexpected list of crawls")
    ids = [c["id"] for c in crawls if isinstance(c, dict) and isinstance(c.get("id"), str) and c["id"].startswith("CC-MAIN-")]
    return ids[:count]  # newest first


def parse_lines(body: bytes) -> List[Dict]:
    out = []
    for line in body.splitlines():
        try:
            row = json.loads(line)
        except ValueError:
            continue
        if isinstance(row, dict) and isinstance(row.get("url"), str):
            out.append(row)
    return out


def query_crawl(crawl: str, domain: str, wait_s: float = RETRY_WAIT_S) -> Tuple[Optional[List[Dict]], str]:
    """Returns (rows, "") or (None, why) when the crawl's index could not be read."""
    params = {"url": f"*.{domain}", "output": "json", "fl": "url,timestamp,status,mime", "limit": PER_CRAWL_LIMIT}
    url = f"https://index.commoncrawl.org/{crawl}-index?" + urllib.parse.urlencode(params)
    try:
        resp = wait_and_retry(lambda: http_request(url, timeout=60), wait_s)
    except TransformError as err:
        return None, str(err)
    if resp.status == 404:
        return [], ""  # "No Captures found"
    if resp.status != 200:
        return None, f"HTTP {resp.status}"
    return parse_lines(resp.body), ""


def host_of(url: str) -> str:
    try:
        return (urllib.parse.urlsplit(url).hostname or "").lower().rstrip(".")
    except ValueError:
        return ""


def category(url: str) -> str:
    try:
        parts = urllib.parse.urlsplit(url)
    except ValueError:
        return PAGES
    path = urllib.parse.unquote(parts.path).lower()
    last = path.rsplit("/", 1)[-1]
    if "." in last and last.rsplit(".", 1)[-1] in FILE_EXTENSIONS:
        return FILES
    segments = [s for s in path.replace("_", "-").split("/") if s]
    words = set(segments) | {s.rsplit(".", 1)[0] for s in segments}
    if any(w in words for w in LOGIN_WORDS):
        return LOGIN
    if any(w in API_WORDS or w.startswith(("api-", "apis")) for w in words):
        return API
    return PAGES


def merge(domain: str, rows_by_crawl: List[Tuple[str, List[Dict]]]) -> Dict[str, Dict]:
    """One record per URL (fragment dropped) with first/last capture, last status and the crawls it is in."""
    urls: Dict[str, Dict] = {}
    for crawl, rows in rows_by_crawl:
        for row in rows:
            url = row["url"].split("#", 1)[0]
            status = str(row.get("status") or "")
            host = host_of(url)
            if not url.startswith(("http://", "https://")) or not (host == domain or host.endswith("." + domain)):
                continue
            if not (status[:1] in ("2", "3") or status in KEEP_STATUS):
                continue
            seen = iso(row.get("timestamp"))
            rec = urls.setdefault(url, {"url": url, "host": host, "first_seen": seen, "last_seen": seen, "status": status,
                                        "mime": str(row.get("mime") or ""), "captures": 0, "crawls": []})
            rec["captures"] += 1
            if seen and (not rec["first_seen"] or seen < rec["first_seen"]):
                rec["first_seen"] = seen
            if seen and seen >= rec["last_seen"]:
                rec["last_seen"], rec["status"] = seen, status
            if crawl not in rec["crawls"]:
                rec["crawls"].append(crawl)
    # Most http:// captures just redirect to the https:// page; keep one of the two.
    return {u: r for u, r in urls.items() if not (u.startswith("http://") and "https://" + u[7:] in urls)}


def build(t: Transform, domain: str, urls: Dict[str, Dict]) -> None:
    subdomains = sorted({r["host"] for r in urls.values() if r["host"] != domain and HOSTNAME.match(r["host"])})
    for name in subdomains[:MAX_SUBDOMAINS]:
        ref = t.add_entity("Subdomain", name, {"source": SOURCE})
        t.link(t.INPUT, ref, "has_subdomain")

    groups: Dict[str, List[Dict]] = {}
    for rec in sorted(urls.values(), key=lambda r: r["url"]):
        groups.setdefault(category(rec["url"]), []).append(rec)
    budget = MAX_URLS
    for cat in CATEGORY_ORDER:
        items = groups.get(cat) or []
        if not items or budget <= 0:
            continue
        shown = items[:budget]
        budget -= len(shown)
        branch = t.add_entity("Collection", collection_name(cat, domain), {"category": cat, "query": domain, "source": SOURCE, "results": len(items), "shown": len(shown)})
        t.link(t.INPUT, branch, "has_results")
        for rec in shown:
            props = {k: rec[k] for k in ("first_seen", "last_seen", "status", "mime", "captures") if rec[k]}
            props.update({"source": SOURCE, "category": cat, "crawls": ", ".join(rec["crawls"])})
            ref = t.add_entity("URL", rec["url"], props)
            t.link(branch, ref, "contains")

    t.data["url_count"] = len(urls)
    t.data["by_category"] = {cat: len(groups.get(cat) or []) for cat in CATEGORY_ORDER}
    t.data["subdomain_count"] = len(subdomains)
    if len(urls) > MAX_URLS:
        t.log(f"{len(urls)} URLs found; added the first {MAX_URLS} to the graph, files and login pages first", "warn")


def crawl_count(t: Transform) -> int:
    try:
        n = int(t.params.get("crawls", DEFAULT_CRAWLS))
    except (TypeError, ValueError):
        raise TransformError("params.crawls must be a number from 1 to 12")
    return max(1, min(MAX_CRAWLS, n))


def handle(t: Transform, wait_s: float = RETRY_WAIT_S, pause_s: float = PAUSE_S) -> None:
    domain = t.value.strip().lower().rstrip(".")
    if not HOSTNAME.match(domain):
        raise TransformError(f"not a domain name: {t.value!r}")
    crawls = latest_crawls(crawl_count(t), wait_s)
    t.log(f"checking {len(crawls)} crawl(s): {', '.join(crawls)}")
    results: List[Tuple[str, List[Dict]]] = []
    failed: List[str] = []
    for i, crawl in enumerate(crawls):
        if i:
            time.sleep(pause_s)
        rows, why = query_crawl(crawl, domain, wait_s)
        if rows is None:
            t.log(f"{crawl}: {why}; skipped", "warn")
            failed.append(crawl)
            continue
        if len(rows) >= PER_CRAWL_LIMIT:
            t.log(f"{crawl}: hit the {PER_CRAWL_LIMIT}-line limit; this crawl has more URLs", "warn")
        results.append((crawl, rows))
    if crawls and len(failed) == len(crawls):
        raise TransformError("the Common Crawl index did not answer for any crawl; it is often busy, try again later")
    urls = merge(domain, results)
    t.log(f"{len(urls)} URL(s) on {domain} and its subdomains")
    t.data["source"] = SOURCE
    t.data["crawls_checked"] = [c for c, _ in results]
    if failed:
        t.data["crawls_failed"] = failed
    t.data["note"] = "Only the crawls checked are covered. No result does NOT mean a page never existed."
    build(t, domain, urls)


if __name__ == "__main__":
    main(handle, accepts={"Domain", "Subdomain"})
