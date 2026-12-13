"""Offline tests for the starter transforms: parsing + graph building, no network."""

import io
import json
import os
import sys
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, HERE)

import domain_to_commoncrawl  # noqa: E402
import domain_to_crtsh  # noqa: E402
import domain_to_dns  # noqa: E402
import domain_to_whois  # noqa: E402
import fetch_page_text  # noqa: E402
import ip_to_internetdb  # noqa: E402
import news_search  # noqa: E402
import username_to_accounts  # noqa: E402
import ip_to_rdap  # noqa: E402
import url_to_headers  # noqa: E402
import web_search  # noqa: E402
from osint_transform import INPUT_REF, HttpResponse, Transform, run  # noqa: E402


def transform(type_, value, params=None, properties=None):
    entity = {"id": "x", "type": type_, "value": value, "properties": properties or {}}
    return Transform({"contract_version": 1, "transform_id": "t", "entity": entity, "params": params or {}})


def doc(t):
    return t.response()


class DnsTests(unittest.TestCase):
    def test_doh_tries_the_next_endpoint_on_a_non_json_reply(self):
        answer = {"Answer": [{"type": 1, "data": "192.0.2.1", "TTL": 60}]}
        replies = [HttpResponse(200, "a", {}, b"<html>oops</html>"), HttpResponse(200, "b", {}, json.dumps(answer).encode())]
        with mock.patch.object(domain_to_dns, "http_request", side_effect=replies):
            self.assertEqual(domain_to_dns.resolve_doh("example.com", "A"), [("A", "192.0.2.1", 60)])

    def test_dnspython_timeouts_become_warnings(self):
        import types

        class DNSException(Exception):
            pass

        class Timeout(DNSException):
            pass

        resolver = types.SimpleNamespace(
            NXDOMAIN=type("NXDOMAIN", (DNSException,), {}), NoAnswer=type("NoAnswer", (DNSException,), {}),
            NoNameservers=type("NoNameservers", (DNSException,), {}), resolve=mock.Mock(side_effect=Timeout("lifetime expired")),
        )
        exception = types.SimpleNamespace(DNSException=DNSException)
        dns = types.SimpleNamespace(resolver=resolver, exception=exception)
        from osint_transform import TransformError

        with mock.patch.dict(sys.modules, {"dns": dns, "dns.resolver": resolver, "dns.exception": exception}):
            with self.assertRaises(TransformError):
                domain_to_dns.resolve_dnspython("example.com", "A")

    def test_parse_doh_filters_by_type(self):
        answer = {"Answer": [{"type": 5, "data": "alias."}, {"type": 1, "data": "192.0.2.1", "TTL": 60}]}
        self.assertEqual(domain_to_dns.parse_doh_answer(answer, "A"), [("A", "192.0.2.1", 60)])

    def test_parse_mx_and_txt(self):
        self.assertEqual(domain_to_dns.parse_mx("10 mail.Example.com."), (10, "mail.example.com"))
        self.assertEqual(domain_to_dns.parse_txt('"v=spf1 " "-all"'), "v=spf1 -all")

    def test_build_links_records_and_merges_txt_into_input(self):
        t = transform("Domain", "example.com")
        domain_to_dns.build(
            t,
            [("A", "192.0.2.1", 60), ("AAAA", "2001:db8::1", 60), ("MX", "10 mx.example.com.", 300), ("NS", "ns1.example.net.", 300), ("TXT", '"v=spf1 -all"', 300), ("A", "garbage", 1)],
        )
        d = doc(t)
        types = [(e["type"], e["value"]) for e in d["entities"]]
        self.assertIn(("IPv4", "192.0.2.1"), types)
        self.assertIn(("IPv6", "2001:db8::1"), types)
        self.assertIn(("Domain", "mx.example.com"), types)
        self.assertIn(("Domain", "ns1.example.net"), types)
        me = next(e for e in d["entities"] if e["value"] == "example.com")
        self.assertEqual(me["properties"]["spf"], "v=spf1 -all")
        self.assertEqual({e["label"] for e in d["edges"]}, {"resolves_to", "mail_handled_by", "name_server"})


class CrtshTests(unittest.TestCase):
    ENTRIES = [
        {"id": 1, "serial_number": "AA", "name_value": "*.example.com\nwww.example.com", "common_name": "example.com", "entry_timestamp": "2026-01-01", "issuer_name": "R3"},
        {"id": 2, "serial_number": "aa", "name_value": "api.example.com", "entry_timestamp": "2025-01-01"},
        {"id": 3, "serial_number": "BB", "name_value": "evil-example.com\nmail.EXAMPLE.com.", "entry_timestamp": "2026-02-01"},
    ]

    def test_extracts_subdomains_and_unique_certs(self):
        t = transform("Domain", "example.com")
        domain_to_crtsh.build(t, "example.com", self.ENTRIES)
        d = doc(t)
        subs = sorted(e["value"] for e in d["entities"] if e["type"] == "Subdomain")
        self.assertEqual(subs, ["api.example.com", "mail.example.com", "www.example.com"])
        certs = [e for e in d["entities"] if e["type"] == "SSL_Cert"]
        self.assertEqual(sorted(c["value"] for c in certs), ["aa", "bb"])
        self.assertTrue(all(e["target"] == INPUT_REF for e in d["edges"] if e["label"] == "issued_to"))

    def test_ignores_names_that_are_not_hostnames(self):
        names = domain_to_crtsh.names_from({"name_value": "https://x.example.com/\nops@example.com\nfoo bar.example.com\na.example.com:443\nok.example.com"})
        self.assertEqual(names, {"ok.example.com"})

    def test_non_json_crtsh_reply_falls_back(self):
        page = HttpResponse(200, "https://crt.sh/", {}, b"<html>busy</html>")
        with mock.patch.object(domain_to_crtsh, "http_request", return_value=page), mock.patch("sys.stderr", io.StringIO()):
            self.assertIsNone(domain_to_crtsh.query_crtsh(transform("Domain", "example.com"), "example.com"))


class CommonCrawlTests(unittest.TestCase):
    COLLINFO = json.dumps([{"id": "CC-MAIN-2026-47"}, {"id": "CC-MAIN-2026-43"}, {"id": "CC-MAIN-2026-39"}, {"id": "not-a-crawl"}]).encode()

    @staticmethod
    def rows(*rows):
        return b"\n".join(json.dumps(dict(zip(("url", "timestamp", "status", "mime"), r))).encode() for r in rows) + b"\nnot json\n"

    def resp(self, body, status=200):
        return HttpResponse(status, "https://index.commoncrawl.org/x", {}, body)

    def run_lookup(self, value, *responses, params=None):
        t = transform("Domain", value, params=params)
        with mock.patch.object(domain_to_commoncrawl, "http_request", side_effect=list(responses)) as req, mock.patch("sys.stderr", io.StringIO()):
            domain_to_commoncrawl.handle(t, wait_s=0, pause_s=0)
        return t, req

    def test_groups_urls_and_finds_subdomains(self):
        crawl1 = self.rows(
            ("https://example.com/", "20261106131331", "200", "text/html"),
            ("https://example.com/", "20261107080942", "200", "text/html"),
            ("https://files.example.com/docs/Plan.PDF#p2", "20261106000000", "200", "application/pdf"),
            ("https://example.com/wp-login.php", "20261106000000", "403", "text/html"),
            ("https://api.example.com/v2/users", "20261106000000", "200", "application/json"),
            ("https://example.com/gone", "20261106000000", "404", "text/html"),
            ("https://evil-example.com/x", "20261106000000", "200", "text/html"),
            ("ftp://example.com/x", "20261106000000", "200", "text/html"),
            ("http://example.com/wp-login.php", "20261106000000", "301", "text/html"),
        )
        crawl2 = self.rows(("https://example.com/", "20261005000000", "301", "text/html"))
        t, req = self.run_lookup("Example.com.", self.resp(self.COLLINFO), self.resp(crawl1), self.resp(crawl2), self.resp(b"", 404), params={"crawls": 3})
        edges = edges_of(t)
        self.assertIn((INPUT_REF, "has_subdomain", "files.example.com"), edges)
        self.assertIn((INPUT_REF, "has_subdomain", "api.example.com"), edges)
        self.assertIn(("Files & documents · example.com", "contains", "https://files.example.com/docs/Plan.PDF"), edges)
        self.assertIn(("Login & admin · example.com", "contains", "https://example.com/wp-login.php"), edges)
        self.assertIn(("Other pages · example.com", "contains", "https://example.com/"), edges)
        values = {e["value"] for e in doc(t)["entities"]}
        self.assertFalse(values & {"https://example.com/gone", "https://evil-example.com/x", "ftp://example.com/x", "evil-example.com", "http://example.com/wp-login.php"})
        home = next(e for e in doc(t)["entities"] if e["value"] == "https://example.com/")["properties"]
        self.assertEqual((home["first_seen"], home["last_seen"], home["status"], home["captures"]), ("2026-10-05T00:00:00Z", "2026-11-07T08:09:42Z", "200", 3))
        self.assertEqual(home["crawls"], "CC-MAIN-2026-47, CC-MAIN-2026-43")
        self.assertEqual(t.data["url_count"], 4)
        self.assertEqual(t.data["crawls_checked"], ["CC-MAIN-2026-47", "CC-MAIN-2026-43", "CC-MAIN-2026-39"])
        self.assertIn("url=%2A.example.com", req.call_args_list[1][0][0])
        self.assertIn("CC-MAIN-2026-47-index", req.call_args_list[1][0][0])

    def test_busy_crawl_is_retried_then_skipped(self):
        busy = self.resp(b"", 503)
        ok = self.rows(("https://example.com/a", "20261106000000", "200", "text/html"))
        t, req = self.run_lookup("example.com", self.resp(self.COLLINFO), busy, self.resp(ok), busy, busy, params={"crawls": 2})
        self.assertEqual(req.call_count, 5)
        self.assertEqual(t.data["crawls_checked"], ["CC-MAIN-2026-47"])
        self.assertEqual(t.data["crawls_failed"], ["CC-MAIN-2026-43"])
        self.assertEqual(t.data["url_count"], 1)

    def test_fails_when_no_crawl_answers(self):
        from osint_transform import TransformError

        busy = self.resp(b"", 503)
        with self.assertRaisesRegex(TransformError, "did not answer"):
            self.run_lookup("example.com", self.resp(self.COLLINFO), busy, busy, params={"crawls": 1})

    def test_nothing_found_adds_nothing(self):
        t, _ = self.run_lookup("example.com", self.resp(self.COLLINFO), self.resp(b'{"message": "No Captures found"}', 404), params={"crawls": 1})
        self.assertEqual(doc(t)["entities"], [])
        self.assertIn("NOT mean", t.data["note"])

    def test_url_cap_keeps_interesting_urls_first(self):
        rows = [(f"https://example.com/page{i:03}", "20261106000000", "200", "text/html") for i in range(200)]
        rows.append(("https://example.com/zz/backup.sql", "20261106000000", "200", "application/sql"))
        t, _ = self.run_lookup("example.com", self.resp(self.COLLINFO), self.resp(self.rows(*rows)), params={"crawls": 1})
        urls = [e["value"] for e in doc(t)["entities"] if e["type"] == "URL"]
        self.assertEqual(len(urls), domain_to_commoncrawl.MAX_URLS)
        self.assertIn("https://example.com/zz/backup.sql", urls)
        self.assertEqual(t.data["url_count"], 201)

    def test_rejects_bad_input_and_params(self):
        from osint_transform import TransformError

        with self.assertRaises(TransformError):
            domain_to_commoncrawl.handle(transform("Domain", "not a domain/"), wait_s=0, pause_s=0)
        with self.assertRaises(TransformError):
            domain_to_commoncrawl.crawl_count(transform("Domain", "example.com", params={"crawls": "many"}))
        self.assertEqual(domain_to_commoncrawl.crawl_count(transform("Domain", "example.com", params={"crawls": 99})), 12)

    def test_categories(self):
        c = domain_to_commoncrawl.category
        self.assertEqual(c("https://example.com/backup.sql.gz"), "Files & documents")
        self.assertEqual(c("https://example.com/Admin/index.php"), "Login & admin")
        self.assertEqual(c("https://example.com/graphql"), "API endpoints")
        self.assertEqual(c("https://example.com/rapid/x"), "Other pages")


class RdapTests(unittest.TestCase):
    RDAP = {
        "name": "APNIC-LABS",
        "handle": "1.1.1.0 - 1.1.1.255",
        "country": "AU",
        "startAddress": "1.1.1.0",
        "endAddress": "1.1.1.255",
        "entities": [
            {"roles": ["abuse"], "vcardArray": ["vcard", [["fn", {}, "text", "Abuse desk"]]]},
            {"roles": ["registrant"], "handle": "ORG-1", "vcardArray": ["vcard", [["fn", {}, "text", "APNIC Research"]]]},
        ],
    }

    def test_prefers_registrant_and_records_asn_as_property(self):
        rdap = ip_to_rdap.parse_rdap(self.RDAP)
        self.assertEqual(rdap["org_name"], "APNIC Research")
        t = transform("IPv4", "1.1.1.1")
        ip_to_rdap.build(t, rdap, ip_to_rdap.parse_ripestat({"data": {"asns": ["13335"], "prefix": "1.1.1.0/24"}}))
        d = doc(t)
        self.assertEqual([(e["type"], e["value"]) for e in d["entities"]], [("IPv4", "1.1.1.1"), ("Organization", "APNIC Research")])
        self.assertEqual(d["entities"][0]["properties"]["asn"], "AS13335")
        self.assertEqual(d["entities"][1]["properties"]["asn"], "AS13335")

    def test_network_details_become_ip_properties(self):
        rdap = ip_to_rdap.parse_rdap({**self.RDAP, "cidr0_cidrs": [{"v4prefix": "1.1.1.0", "length": 24}]})
        t = transform("IPv4", "1.1.1.1")
        ip_to_rdap.build(t, rdap, ip_to_rdap.parse_ripestat({"data": {"asns": ["13335"], "prefix": "1.1.1.0/24"}}))
        d = doc(t)
        ip = d["entities"][0]["properties"]
        self.assertEqual((ip["netblocks"], ip["announced_prefix"], ip["asn"]), (["1.1.1.0/24"], "1.1.1.0/24", "AS13335"))
        self.assertEqual(d["edges"], [{"source": INPUT_REF, "target": "e2", "label": "registered_to"}])

    def test_rejects_private_ips(self):
        out = io.StringIO()
        req = {"contract_version": 1, "transform_id": "ip_to_rdap", "entity": {"id": "x", "type": "IPv4", "value": "10.0.0.1"}}
        with mock.patch("sys.stderr", io.StringIO()):
            code = run(ip_to_rdap.handle, stdin=io.StringIO(json.dumps(req)), stdout=out)
        self.assertEqual(code, 1)


class HeadersTests(unittest.TestCase):
    def test_redirect_chain_and_security_headers(self):
        chain = [
            {"url": "http://example.com", "status": 301, "headers": {"Location": "https://example.com/", "Server": "nginx"}},
            {"url": "https://example.com/", "status": 200, "headers": {"Strict-Transport-Security": "max-age=1"}},
        ]
        t = transform("URL", "http://example.com")
        url_to_headers.build(t, chain)
        d = doc(t)
        me = d["entities"][0]
        self.assertEqual(me["properties"]["header_server"], "nginx")
        self.assertIn("content-security-policy", me["properties"]["security_headers_missing"])
        self.assertEqual(d["edges"], [{"source": INPUT_REF, "target": "e2", "label": "redirects_to"}])
        final = d["entities"][1]["properties"]
        self.assertEqual(final["http_status"], 200)
        self.assertIn("strict-transport-security", final["security_headers_present"])

    def test_does_not_follow_redirects_off_http(self):
        resp = HttpResponse(302, "http://example.com", {"Location": "ftp://attacker.example/x"}, b"")
        with mock.patch("url_to_headers.http_request", return_value=resp) as req:
            chain = url_to_headers.fetch_chain("http://example.com")
        self.assertEqual(req.call_count, 1)
        self.assertEqual(len(chain), 1)
        self.assertEqual(chain[0]["refused_redirect"], "ftp://attacker.example/x")

    def test_domain_input_creates_served_url(self):
        t = transform("Domain", "example.com")
        url_to_headers.build(t, [{"url": "https://example.com", "status": 200, "headers": {}}])
        self.assertEqual(doc(t)["edges"][0]["label"], "serves")


class SearchTests(unittest.TestCase):
    BRAVE = {"web": {"results": [
        {"url": "https://example.com/a", "title": "Example <strong>A</strong>", "description": "Snippet <strong>one</strong> &amp; more"},
        {"url": "https://example.com/a", "title": "Dup", "description": ""},
        {"url": "javascript:alert(1)", "title": "Bad"},
        {"url": "https://example.org/b", "title": "B"},
    ]}}

    def test_parses_brave_results(self):
        results = web_search.parse_brave(self.BRAVE)
        self.assertEqual([r["url"] for r in results], ["https://example.com/a", "https://example.org/b"])
        self.assertEqual(results[0], {"url": "https://example.com/a", "title": "Example A", "snippet": "Snippet one & more"})

    def test_uses_brave_when_a_key_is_stored(self):
        t = transform("Organization", "ACME")
        resp = HttpResponse(200, web_search.BRAVE_ENDPOINT, {}, json.dumps(self.BRAVE).encode())
        with mock.patch.dict(os.environ, {"OSINT_KEY_BRAVE_SEARCH_API_KEY": "k-123"}), mock.patch.object(
            web_search, "http_request", return_value=resp
        ) as req, mock.patch("sys.stderr", io.StringIO()):
            web_search.handle(t)
        url, kwargs = req.call_args[0][0], req.call_args[1]
        self.assertTrue(url.startswith(web_search.BRAVE_ENDPOINT + "?q=ACME"))
        self.assertEqual(kwargs["headers"]["X-Subscription-Token"], "k-123")
        self.assertNotIn("k-123", url)
        self.assertEqual((t.data["provider"], t.data["limited"]), ("brave-search-api", False))

    def test_without_a_key_only_official_free_apis_are_used(self):
        t = transform("Organization", "ACME")
        fallback = [{"url": "https://acme.example", "title": "ACME", "snippet": ""}]
        with mock.patch.dict(os.environ, {}, clear=False), mock.patch.object(web_search, "search_brave") as brave, mock.patch.object(
            web_search, "search_fallback", return_value=fallback
        ), mock.patch("sys.stderr", io.StringIO()):
            os.environ.pop("OSINT_KEY_BRAVE_SEARCH_API_KEY", None)
            web_search.handle(t)
        brave.assert_not_called()
        self.assertEqual(t.data["provider"], "duckduckgo-instant-answer+wikipedia")
        self.assertTrue(t.data["limited"])
        self.assertIn("BRAVE_SEARCH_API_KEY", t.data["note"])
        self.assertEqual(doc(t)["entities"][0]["value"], "https://acme.example")

    def test_rejected_key_falls_back_and_says_why(self):
        t = transform("Organization", "ACME")
        rejected = HttpResponse(401, web_search.BRAVE_ENDPOINT, {}, b"{}")
        with mock.patch.dict(os.environ, {"OSINT_KEY_BRAVE_SEARCH_API_KEY": "bad"}), mock.patch.object(
            web_search, "http_request", return_value=rejected
        ), mock.patch.object(web_search, "search_fallback", return_value=[]), mock.patch("sys.stderr", io.StringIO()):
            web_search.handle(t)
        self.assertTrue(t.data["limited"])
        self.assertIn("key was rejected", t.data["note"])

    def test_fallback_parsers_skip_duckduckgo_category_links(self):
        ia = {"AbstractURL": "https://en.wikipedia.org/wiki/X", "AbstractText": "X is", "Heading": "X",
              "RelatedTopics": [{"FirstURL": "https://duckduckgo.com/c/Thing", "Text": "Thing"}]}
        self.assertEqual([r["url"] for r in web_search.parse_instant_answer(ia)], ["https://en.wikipedia.org/wiki/X"])
        wiki = {"query": {"search": [{"title": "ACME Corp", "snippet": "<span>ACME</span> &amp; co"}]}}
        self.assertEqual(web_search.parse_wikipedia(wiki)[0], {"url": "https://en.wikipedia.org/wiki/ACME_Corp", "title": "ACME Corp", "snippet": "ACME & co"})

    def test_never_contacts_search_result_pages(self):
        source = open(web_search.__file__).read() + open(news_search.__file__).read()
        for scraped in ("html.duckduckgo.com", "lite.duckduckgo.com", "bing.com"):
            self.assertNotIn(scraped, source)


def edges_of(t):
    """(source value, label, target value) triples, with the input shown as "$input"."""
    d = doc(t)
    value = {e["ref"]: e["value"] for e in d["entities"]}
    value[INPUT_REF] = INPUT_REF
    return {(value[e["source"]], e["label"], value[e["target"]]) for e in d["edges"]}


class GroupingTests(unittest.TestCase):
    RESULTS = [
        {"url": f"https://{u}", "title": u, "snippet": ""}
        for u in (
            "examplecorp.lv/", "www.examplecorp.lv/game/", "play.google.com/store/apps/a", "play.google.com/store/apps/b",
            "www.youtube.com/watch?v=1", "www.la.lv/article", "kursors.lv/2026/07/05/x",
        )
    ]

    def run_search(self, t):
        with mock.patch.object(web_search, "search", return_value=(self.RESULTS, "brave-search-api", None)), mock.patch("sys.stderr", io.StringIO()):
            web_search.handle(t)
        return edges_of(t)

    def test_groups_results_into_branches(self):
        edges = self.run_search(transform("Domain", "examplecorp.lv"))
        self.assertIn((INPUT_REF, "has_results", "Site pages · examplecorp.lv"), edges)
        self.assertIn(("Site pages · examplecorp.lv", "contains", "https://www.examplecorp.lv/game/"), edges)
        self.assertIn(("Apps · examplecorp.lv", "contains", "https://play.google.com/store/apps/a"), edges)
        self.assertIn(("Other sites · examplecorp.lv", "contains", "https://kursors.lv/2026/07/05/x"), edges)
        # A lone result in its category is not worth a branch.
        self.assertIn((INPUT_REF, "mentioned_in", "https://www.youtube.com/watch?v=1"), edges)
        self.assertEqual(sum(1 for s, _, _ in edges if s == INPUT_REF), 4)

    def test_branch_lists_before_its_results(self):
        t = transform("Domain", "examplecorp.lv")
        self.run_search(t)
        types = [e["type"] for e in doc(t)["entities"]]
        self.assertEqual(types[0], "Collection")

    def test_search_from_a_branch_adds_to_it(self):
        t = transform("Collection", "Other sites · examplecorp.lv", properties={"query": "examplecorp.lv"})
        edges = self.run_search(t)
        self.assertEqual(t.data["query"], "examplecorp.lv")
        self.assertTrue(all(s == INPUT_REF and label == "contains" for s, label, _ in edges))
        self.assertFalse(any(e["type"] == "Collection" for e in doc(t)["entities"]))

    def test_branch_query_falls_back_to_its_value(self):
        from osint_transform import search_query

        self.assertEqual(search_query(transform("Collection", "News · ACME Corp")), "ACME Corp")
        self.assertEqual(search_query(transform("Person", " Jane ", params={"query": "Jane Doe Riga"})), "Jane Doe Riga")


class NewsTests(unittest.TestCase):
    GDELT = json.dumps({"articles": [
        {"url": "https://news.example.lv/a?language=lv", "title": "App teaches  security", "seendate": "20261031T101500Z", "domain": "news.example.lv"},
        {"url": "https://news.example.lv/a?language=lv", "title": "Dup", "seendate": "20261031T101500Z"},
        {"url": "https://b.example/x", "title": "Direct", "seendate": "bogus"},
        {"url": "javascript:alert(1)", "title": "Bad"},
    ]}).encode()

    def setUp(self):
        patcher = mock.patch.dict(os.environ)
        patcher.start()
        self.addCleanup(patcher.stop)
        os.environ.pop("OSINT_KEY_BRAVE_SEARCH_API_KEY", None)

    def gdelt(self, body=None, status=200):
        return HttpResponse(status, news_search.GDELT_ENDPOINT, {}, self.GDELT if body is None else body)

    def test_parses_gdelt_articles(self):
        items = news_search.parse_gdelt(json.loads(self.GDELT))
        self.assertEqual([i["url"] for i in items], ["https://news.example.lv/a?language=lv", "https://b.example/x"])
        self.assertEqual(items[0]["published"], "2026-10-31T10:15:00Z")
        self.assertEqual(items[0]["outlet"], "news.example.lv")
        self.assertEqual(items[0]["title"], "App teaches security")
        self.assertEqual(items[1]["published"], "")

    def test_searches_the_query_as_a_phrase(self):
        self.assertEqual(news_search.gdelt_query(" ACME   Corp "), '"ACME Corp"')
        self.assertEqual(news_search.gdelt_query('"ACME" sourcecountry:latvia'), '"ACME" sourcecountry:latvia')

    def test_gdelt_text_errors_are_reported(self):
        from osint_transform import TransformError

        with mock.patch.object(news_search, "http_request", return_value=self.gdelt(b"The specified phrase is too short.")):
            with self.assertRaisesRegex(TransformError, "phrase is too short"):
                news_search.search_gdelt("ab")
        busy, ok = self.gdelt(b"", 429), self.gdelt()
        with mock.patch.object(news_search, "http_request", side_effect=[busy, ok]):
            self.assertEqual(len(news_search.search_gdelt("ACME", wait_s=0)), 2)  # one retry after waiting
        with mock.patch.object(news_search, "http_request", return_value=busy):
            with self.assertRaisesRegex(TransformError, "5 seconds"):
                news_search.search_gdelt("ACME", wait_s=0)
        with mock.patch.object(news_search, "http_request", return_value=self.gdelt(b"")):
            self.assertEqual(news_search.search_gdelt("ACME"), [])

    def test_articles_go_under_a_news_branch(self):
        t = transform("Domain", "examplecorp.lv")
        with mock.patch.object(news_search, "http_request", return_value=self.gdelt()), mock.patch("sys.stderr", io.StringIO()):
            news_search.handle(t)
        edges = edges_of(t)
        self.assertIn((INPUT_REF, "has_results", "News · examplecorp.lv"), edges)
        self.assertIn(("News · examplecorp.lv", "contains", "https://b.example/x"), edges)
        article = next(e for e in doc(t)["entities"] if e["value"].startswith("https://news."))
        self.assertEqual(article["properties"]["outlet"], "news.example.lv")
        self.assertEqual(t.data["provider"], "gdelt")

    def test_uses_brave_news_when_a_key_is_stored(self):
        t = transform("Person", "Jane Doe")
        brave = {"results": [{"url": "https://c.example/n", "title": "<strong>Jane</strong> Doe", "description": "d", "page_age": "2026-10-31T08:15:00", "meta_url": {"hostname": "c.example"}}]}
        os.environ["OSINT_KEY_BRAVE_SEARCH_API_KEY"] = "k"
        resp = HttpResponse(200, news_search.BRAVE_NEWS_ENDPOINT, {}, json.dumps(brave).encode())
        with mock.patch.object(news_search, "http_request", return_value=resp) as req, mock.patch("sys.stderr", io.StringIO()):
            news_search.handle(t)
        self.assertTrue(req.call_args[0][0].startswith(news_search.BRAVE_NEWS_ENDPOINT))
        self.assertEqual(t.data["provider"], "brave-news-api")
        self.assertEqual(t.data["results"][0], {"url": "https://c.example/n", "title": "Jane Doe", "snippet": "d", "published": "2026-10-31T08:15:00Z", "outlet": "c.example"})

    def test_brave_failure_falls_back_to_gdelt(self):
        t = transform("Person", "Jane Doe")
        os.environ["OSINT_KEY_BRAVE_SEARCH_API_KEY"] = "bad"
        rejected = HttpResponse(403, news_search.BRAVE_NEWS_ENDPOINT, {}, b"{}")
        with mock.patch.object(news_search, "http_request", side_effect=[rejected, self.gdelt()]), mock.patch("sys.stderr", io.StringIO()):
            news_search.handle(t)
        self.assertEqual(t.data["provider"], "gdelt")

    def test_run_on_the_news_branch_adds_to_it(self):
        t = transform("Collection", "News · examplecorp.lv", properties={"query": "examplecorp.lv"})
        with mock.patch.object(news_search, "http_request", return_value=self.gdelt()) as req, mock.patch("sys.stderr", io.StringIO()):
            news_search.handle(t)
        self.assertIn("query=%22examplecorp.lv%22", req.call_args[0][0])
        self.assertEqual({(s, label) for s, label, _ in edges_of(t)}, {(INPUT_REF, "contains")})

    def test_no_articles_adds_nothing(self):
        t = transform("Person", "Nobody")
        with mock.patch.object(news_search, "http_request", return_value=self.gdelt(b'{"articles": []}')), mock.patch("sys.stderr", io.StringIO()):
            news_search.handle(t)
        self.assertEqual(doc(t)["entities"], [])


class WhoisTests(unittest.TestCase):
    LV = """[Domain]
Domain: examplecorp.lv
Status: active

[Holder]
Type: Natural person
Country: LV
Visit: https://www.nic.lv/whois/contact/examplecorp.lv to contact.

[Nservers]
Nserver: ns1.example.net
Nserver: ns2.example.net

[Whois]
Updated: 2026-11-27T06:12:38.254099+00:00

% It is permitted to use the WHOIS service only for technical needs.
"""
    GENERIC = """Domain Name: EXAMPLE.ORG
Registrar: Example Registrar, LLC
Creation Date: 1995-08-31T04:00:00Z
Registry Expiry Date: 2027-08-30T04:00:00Z
Registrant Name: REDACTED FOR PRIVACY
Registrant Organization: ACME Corp
Registrant Country: DE
Registrant Email: Please query the RDDS service of the Registrar of Record
Name Server: A.IANA-SERVERS.NET
Name Server: B.IANA-SERVERS.NET
Domain Status: clientTransferProhibited https://icann.org/epp#clientTransferProhibited
"""

    def run_with(self, t, rec):
        with mock.patch.object(domain_to_whois, "lookup", return_value=rec), mock.patch("sys.stderr", io.StringIO()):
            domain_to_whois.handle(t)
        return doc(t)

    def test_parses_lv_sections(self):
        rec = domain_to_whois.parse_whois(self.LV)
        self.assertEqual(rec["registrant_kind"], "person")
        self.assertEqual(rec["registrant_country"], "LV")
        self.assertEqual(rec["registrant_contact_form"], "https://www.nic.lv/whois/contact/examplecorp.lv")
        self.assertEqual(rec["name_servers"], ["ns1.example.net", "ns2.example.net"])
        self.assertNotIn("updated", rec)  # the [Whois] section's timestamp is the query time, not a domain change

    def test_parses_generic_whois_and_skips_redacted_values(self):
        rec = domain_to_whois.parse_whois(self.GENERIC)
        self.assertEqual(rec["registrar"], "Example Registrar, LLC")
        self.assertEqual(rec["created"], "1995-08-31T04:00:00Z")
        self.assertEqual(rec["expires"], "2027-08-30T04:00:00Z")
        self.assertIsNone(rec["registrant_name"])
        self.assertEqual(rec["registrant_org"], "ACME Corp")
        self.assertIsNone(rec.get("registrant_email"))
        self.assertEqual(rec["status"], ["clientTransferProhibited"])
        self.assertEqual(rec["name_servers"], ["a.iana-servers.net", "b.iana-servers.net"])

    def test_parses_rdap_entities(self):
        rdap = {
            "events": [{"eventAction": "registration", "eventDate": "2007-10-09T18:20:50Z"}],
            "nameservers": [{"ldhName": "NS1.EXAMPLE.NET."}],
            "entities": [
                {"roles": ["registrar"], "publicIds": [{"type": "IANA Registrar ID", "identifier": "292"}],
                 "vcardArray": ["vcard", [["fn", {}, "text", "MarkMonitor Inc."]]]},
                {"roles": ["registrant"], "vcardArray": ["vcard", [["fn", {}, "text", ""], ["adr", {"cc": "US"}, "text", ["", "", "", "", "CA", "", ""]],
                 ["contact-uri", {}, "uri", "https://domains.example/whois/contact/x.com"]]]},
            ],
        }
        rec = domain_to_whois.parse_rdap(rdap)
        self.assertEqual((rec["registrar"], rec["registrar_iana_id"], rec["created"]), ("MarkMonitor Inc.", "292", "2007-10-09T18:20:50Z"))
        self.assertEqual(rec["name_servers"], ["ns1.example.net"])
        self.assertEqual(rec["registrant_country"], "US")
        self.assertIsNone(rec["registrant_name"])
        self.assertEqual(rec["registrant_contact_form"], "https://domains.example/whois/contact/x.com")

    def test_withheld_registrant_becomes_a_note_not_an_entity(self):
        rec = {k: v for k, v in domain_to_whois.parse_whois(self.LV).items() if v is not None}
        rec["source"] = "whois:whois.nic.lv"
        d = self.run_with(transform("Domain", "examplecorp.lv"), rec)
        self.assertEqual([e["type"] for e in d["entities"]], ["Domain"])
        props = d["entities"][0]["properties"]
        self.assertIn("private person in LV", props["registrant"])
        self.assertIn("nic.lv/whois/contact", props["registrant"])

    def test_published_registrant_and_registrar_become_entities(self):
        rec = {"source": "rdap", "registrar": "Example Registrar, LLC", "registrant_org": "ACME Corp", "registrant_email": "dns@acme.example", "registrant_seen": True}
        d = self.run_with(transform("Domain", "acme.example"), rec)
        found = {(e["type"], e["value"]) for e in d["entities"]}
        self.assertIn(("Organization", "ACME Corp"), found)
        self.assertIn(("Email", "dns@acme.example"), found)
        self.assertIn((INPUT_REF, "registered_with", "Example Registrar, LLC"), edges_of_whois(d))
        self.assertIn((INPUT_REF, "registered_to", "ACME Corp"), edges_of_whois(d))

    def test_subdomain_is_looked_up_at_its_registered_parent(self):
        t = transform("Subdomain", "www.shop.example.co.uk")
        self.assertEqual(domain_to_whois.candidates(t), ["www.shop.example.co.uk", "shop.example.co.uk", "example.co.uk", "co.uk"])
        calls = []

        def fake_lookup(_t, domain):
            calls.append(domain)
            return {"source": "rdap", "registrar": "R"} if domain == "example.co.uk" else None

        with mock.patch.object(domain_to_whois, "lookup", side_effect=fake_lookup), mock.patch("sys.stderr", io.StringIO()):
            domain_to_whois.handle(t)
        self.assertEqual(calls, ["www.shop.example.co.uk", "shop.example.co.uk", "example.co.uk"])
        self.assertIn((INPUT_REF, "subdomain_of", "example.co.uk"), edges_of_whois(doc(t)))

    def test_rejects_non_domains_and_reports_unregistered(self):
        from osint_transform import TransformError

        with self.assertRaises(TransformError):
            domain_to_whois.candidates(transform("Domain", "not a domain"))
        self.assertTrue(domain_to_whois.looks_unregistered("Status: free"))
        with mock.patch.object(domain_to_whois, "rdap_lookup", return_value=None), mock.patch.object(
            domain_to_whois, "whois_server_for", return_value="whois.nic.lv"
        ), mock.patch.object(domain_to_whois, "whois_query", return_value="[Error]\nToken: invalid_query_error\nMessage: Invalid query 'www.examplecorp.lv'.\n"), mock.patch(
            "sys.stderr", io.StringIO()
        ):
            self.assertIsNone(domain_to_whois.lookup(transform("Subdomain", "www.examplecorp.lv"), "www.examplecorp.lv"))
        with mock.patch.object(domain_to_whois, "lookup", return_value=None), mock.patch("sys.stderr", io.StringIO()):
            with self.assertRaises(TransformError):
                domain_to_whois.handle(transform("Domain", "nothing-here.example"))


def edges_of_whois(d):
    value = {e["ref"]: e["value"] for e in d["entities"]}
    value[INPUT_REF] = INPUT_REF
    return {(value[e["source"]], e["label"], value[e["target"]]) for e in d["edges"]}


class FallbackTests(unittest.TestCase):
    def test_fallback_survives_one_source_failing(self):
        from osint_transform import TransformError

        wiki = HttpResponse(200, "w", {}, json.dumps({"query": {"search": [{"title": "ACME", "snippet": ""}]}}).encode())
        with mock.patch.object(web_search, "http_request", side_effect=[TransformError("timed out"), wiki]), mock.patch("sys.stderr", io.StringIO()):
            results = web_search.search_fallback(transform("Organization", "ACME"), "ACME")
        self.assertEqual([r["title"] for r in results], ["ACME"])
        with mock.patch.object(web_search, "http_request", side_effect=TransformError("down")), mock.patch("sys.stderr", io.StringIO()):
            with self.assertRaises(TransformError):
                web_search.search_fallback(transform("Organization", "ACME"), "ACME")

    def test_fallback_marks_results_as_limited(self):
        t = transform("Person", "Jane Doe")
        with mock.patch.object(t, "api_key", return_value=None), mock.patch.object(web_search, "search_fallback", return_value=[]), mock.patch(
            "sys.stderr", io.StringIO()
        ):
            web_search.handle(t)
        self.assertTrue(t.data["limited"])
        self.assertIn("NOT evidence", t.data["note"])

    def test_certspotter_fallback_builds_subdomains_and_fingerprinted_certs(self):
        t = transform("Domain", "examplecorp.lv")
        with mock.patch.object(domain_to_crtsh, "query_crtsh", return_value=None), mock.patch.object(
            domain_to_crtsh,
            "query_certspotter",
            return_value=[{"cert_sha256": "AB12", "dns_names": ["*.examplecorp.lv", "examplecorp.lv", "www.examplecorp.lv"], "not_before": "2026-11-15"}],
        ):
            domain_to_crtsh.handle(t)
        d = doc(t)
        self.assertEqual(t.data["source"], "certspotter")
        self.assertEqual([(e["type"], e["value"]) for e in d["entities"]], [("Subdomain", "www.examplecorp.lv"), ("SSL_Cert", "ab12")])

    def test_detects_cloudflare_challenge(self):
        from osint_transform import is_bot_challenge

        self.assertTrue(is_bot_challenge(HttpResponse(403, "u", {}, b"<title>Just a moment...</title>")))
        self.assertTrue(is_bot_challenge(HttpResponse(403, "u", {"cf-mitigated": "challenge"}, b"")))
        self.assertFalse(is_bot_challenge(HttpResponse(403, "u", {}, b"Forbidden")))
        self.assertFalse(is_bot_challenge(HttpResponse(200, "u", {}, b"just a moment")))


class PageTextTests(unittest.TestCase):
    def test_extracts_readable_text(self):
        page = """<html><head><title> Hi </title><meta name="description" content="Desc"><script>var x=1</script></head>
        <body><h1>Header</h1><p>Hello <b>world</b></p><a href="/about">About</a><style>.x{}</style></body></html>"""
        out = fetch_page_text.extract(page, "https://example.com/index.html")
        self.assertEqual(out["title"], "Hi")
        self.assertEqual(out["description"], "Desc")
        self.assertIn("Hello world", out["text"])
        self.assertNotIn("var x", out["text"])
        self.assertEqual(out["links"], ["https://example.com/about"])


    def test_content_type_is_case_insensitive(self):
        page = HttpResponse(200, "https://example.com/", {"Content-Type": "Text/HTML; charset=UTF-8"}, b"<title>Hi</title><p>Hello there</p>")
        t = transform("URL", "https://example.com/")
        with mock.patch.object(fetch_page_text, "http_request", return_value=page), mock.patch("sys.stderr", io.StringIO()):
            fetch_page_text.handle(t)
        self.assertIn("Hello there", json.dumps(doc(t)))


class TrackingCodeTests(unittest.TestCase):
    def test_extracts_tracking_codes_in_context(self):
        raw = """
        <script async src="https://www.googletagmanager.com/gtag/js?id=G-ABC123XYZ"></script>
        <script>gtag('config', 'AW-123456789'); ga('create', 'UA-12345678-1', 'auto');</script>
        <script>(function(w,d,s,l,i){})(window,document,'script','dataLayer','GTM-ABCD12');</script>
        <ins data-ad-client="ca-pub-1234567890123456"></ins>
        <p>Not a code: G-UNIT, GTM-</p>
        """
        self.assertEqual(
            fetch_page_text.tracking_codes(raw),
            ["UA-12345678-1", "GTM-ABCD12", "G-ABC123XYZ", "AW-123456789", "pub-1234567890123456"],
        )


class InternetDbTests(unittest.TestCase):
    def test_ports_hostnames_and_vulns(self):
        t = transform("IPv4", "192.0.2.10")
        ip_to_internetdb.build(t, "192.0.2.10", {"ports": [443, 22], "hostnames": ["www.example.com", "example.org"], "cpes": ["cpe:/a:nginx:nginx"], "vulns": ["CVE-2021-1"], "tags": ["cdn"]})
        d = doc(t)
        me = d["entities"][0]["properties"]
        self.assertEqual((me["open_ports"], me["vulns"], me["cpes"]), ([22, 443], ["CVE-2021-1"], ["cpe:/a:nginx:nginx"]))
        values = [(e["type"], e["value"]) for e in d["entities"][1:]]
        self.assertEqual(values, [("Port_Service", "192.0.2.10:22"), ("Port_Service", "192.0.2.10:443"), ("Subdomain", "www.example.com"), ("Domain", "example.org")])
        self.assertEqual({e["label"] for e in d["edges"]}, {"exposes_port", "hosts"})

    def test_ipv6_ports_are_bracketed(self):
        t = transform("IPv6", "2001:db8::1")
        ip_to_internetdb.build(t, "2001:db8::1", {"ports": [443]})
        self.assertIn("[2001:db8::1]:443", [e["value"] for e in doc(t)["entities"]])

    def test_rejects_private_addresses_and_handles_no_data(self):
        with mock.patch("sys.stderr", io.StringIO()):
            req = {"contract_version": 1, "transform_id": "x", "entity": {"id": "x", "type": "IPv4", "value": "10.0.0.1"}}
            self.assertEqual(run(ip_to_internetdb.handle, stdin=io.StringIO(json.dumps(req)), stdout=io.StringIO()), 1)
        t = transform("IPv4", "1.1.1.1")
        with mock.patch.object(ip_to_internetdb, "http_request", return_value=HttpResponse(404, "u", {}, b"{}")), mock.patch("sys.stderr", io.StringIO()):
            ip_to_internetdb.handle(t)
        self.assertEqual((t.data["found"], doc(t)["entities"]), (False, []))


class UsernameTests(unittest.TestCase):
    SITES = [
        {"name": "Alpha", "uri_check": "https://alpha.example/{account}", "e_code": 200, "e_string": "profile", "m_string": "not found", "cat": "social"},
        {"name": "Beta", "uri_check": "https://beta.example/api", "uri_pretty": "https://beta.example/u/{account}", "post_body": '{"u":"{account}"}', "e_code": 200, "e_string": '"id"', "cat": "coding"},
        {"name": "Gamma", "uri_check": "https://gamma.example/{account}", "e_code": 200, "e_string": "profile", "cat": "social"},
        {"name": "Hidden", "uri_check": "https://nsfw.example/{account}", "e_code": 200, "e_string": "x", "cat": "xx NSFW xx"},
        {"name": "Dots", "uri_check": "https://{account}.blog.example/", "strip_bad_char": ".", "e_code": 200, "e_string": "blog", "cat": "blog"},
    ]

    def fake_http(self, url, method="GET", data=None, headers=None, timeout=0):
        if "alpha" in url:
            return HttpResponse(200, url, {}, b"<div>profile</div>")
        if "beta" in url:
            self.assertEqual((method, data), ("POST", b'{"u":"j.doe"}'))
            return HttpResponse(200, url, {}, b'{"id": 1}')
        if "gamma" in url:
            return HttpResponse(200, url, {}, b"profile not found")  # e_string present but m_string? none -> but check status
        if "blog" in url:
            self.assertIn("jdoe.blog.example", url)  # dots stripped
            return HttpResponse(404, url, {}, b"")
        raise AssertionError(f"unexpected request {url}")

    def test_checks_sites_and_returns_profiles(self):
        t = transform("Alias", "@j.doe")
        with mock.patch.object(username_to_accounts, "load_sites", return_value=(self.SITES, "CC BY-SA")), mock.patch.object(
            username_to_accounts, "http_request", side_effect=self.fake_http
        ), mock.patch("sys.stderr", io.StringIO()):
            username_to_accounts.handle(t)
        d = doc(t)
        self.assertEqual(sorted(e["value"] for e in d["entities"]), ["https://alpha.example/j.doe", "https://beta.example/u/j.doe", "https://gamma.example/j.doe"])
        self.assertEqual(t.data["checked"], 4)  # NSFW skipped by default
        self.assertTrue(all(e["label"] == "used_on" for e in d["edges"]))

    def test_account_is_encoded_for_urls_and_bodies(self):
        seen = []

        def http(url, method="GET", data=None, headers=None, timeout=0):
            seen.append((url, data))
            return HttpResponse(200, url, {}, b'profile "id"')

        sites = [self.SITES[0], self.SITES[1], {"name": "Form", "uri_check": "https://form.example/", "post_body": "user={account}", "e_code": 200, "e_string": "profile"}]
        with mock.patch.object(username_to_accounts, "http_request", side_effect=http):
            results = [username_to_accounts.check_site(s, 'a/b?c"ü') for s in sites]
        self.assertEqual(seen[0][0], "https://alpha.example/a%2Fb%3Fc%22%C3%BC")
        self.assertEqual(json.loads(seen[1][1]), {"u": 'a/b?c"ü'})
        self.assertEqual(seen[2][1], b"user=a%2Fb%3Fc%22%C3%BC")
        self.assertEqual(results[1][1], "https://beta.example/u/a%2Fb%3Fc%22%C3%BC")

    def test_site_list_is_cached_privately_and_atomically(self):
        import tempfile

        good = json.dumps({"license": ["CC BY-SA"], "sites": self.SITES}).encode()
        with tempfile.TemporaryDirectory() as home, mock.patch.dict(os.environ, {"HOME": home, "APPDATA": home}), mock.patch("sys.stderr", io.StringIO()):
            with mock.patch.object(username_to_accounts, "http_request", return_value=HttpResponse(200, "u", {}, good)):
                sites, _ = username_to_accounts.load_sites(transform("Alias", "x"))
            path = username_to_accounts.cache_file()
            self.assertTrue(path.startswith(home))
            self.assertEqual(len(sites), len(self.SITES))
            if os.name == "posix":
                self.assertEqual(os.stat(os.path.dirname(path)).st_mode & 0o077, 0)
            # A broken download must not replace the good cached copy.
            os.utime(path, (0, 0))
            with mock.patch.object(username_to_accounts, "http_request", return_value=HttpResponse(200, "u", {}, b'{"sites": [')):
                sites, _ = username_to_accounts.load_sites(transform("Alias", "x"))
            self.assertEqual(len(sites), len(self.SITES))

    def test_missing_marker_rejects_hit(self):
        site = {"e_code": 200, "e_string": "profile", "m_string": "not found"}
        self.assertTrue(username_to_accounts.is_hit(site, 200, "profile"))
        self.assertFalse(username_to_accounts.is_hit(site, 200, "profile not found"))
        self.assertFalse(username_to_accounts.is_hit(site, 404, "profile"))

    def test_rejects_usernames_with_spaces(self):
        with mock.patch("sys.stderr", io.StringIO()):
            req = {"contract_version": 1, "transform_id": "x", "entity": {"id": "x", "type": "Alias", "value": "dark lord"}}
            self.assertEqual(run(username_to_accounts.handle, stdin=io.StringIO(json.dumps(req)), stdout=io.StringIO()), 1)


class HttpHelperTests(unittest.TestCase):
    def test_timeouts_become_transform_errors(self):
        import socket

        from osint_transform import TransformError, http_request

        opener = mock.Mock(open=mock.Mock(side_effect=socket.timeout("timed out")))
        with mock.patch("osint_transform._default_opener", return_value=opener):
            with self.assertRaises(TransformError):
                http_request("https://example.com")


    def test_non_ascii_urls_are_encoded_not_crashing(self):
        from osint_transform import TransformError, ascii_url, http_request

        self.assertEqual(ascii_url("https://bücher.example/päth?q=ü#x"), "https://xn--bcher-kva.example/p%C3%A4th?q=%C3%BC#x")
        self.assertEqual(ascii_url("https://example.com/a?b=1"), "https://example.com/a?b=1")
        opener = mock.Mock(open=mock.Mock(side_effect=lambda req, timeout: self.fail("must not be opened")))
        with self.assertRaises(TransformError):
            http_request("https://" + "ä" * 70 + ".example/", opener=opener)  # label too long for IDNA

    def test_socks_addresses_keep_ip_literals_and_limit_names(self):
        from osint_transform import _socks_address

        self.assertEqual(_socks_address("192.0.2.1"), b"\x01\xc0\x00\x02\x01")
        self.assertEqual(_socks_address("[2001:db8::1]")[:1], b"\x04")
        self.assertEqual(len(_socks_address("2001:db8::1")), 17)
        self.assertEqual(_socks_address("example.com"), b"\x03\x0bexample.com")
        with self.assertRaises(OSError):
            _socks_address(".".join(["a" * 60] * 5))  # valid labels, but over 255 bytes

    def test_openers_refuse_ftp_and_file_urls(self):
        # FTP would bypass OSINT_PROXY (and urllib follows redirects to ftp://); file:// reads local files.
        from osint_transform import TransformError, build_opener, http_request

        for env in ({}, {"OSINT_PROXY": "socks5h://127.0.0.1:9"}, {"OSINT_PROXY": "http://127.0.0.1:9"}):
            with mock.patch.dict(os.environ, env):
                opener = build_opener()
                for url in ("ftp://127.0.0.1:9/x", "file:///etc/hosts"):
                    with self.assertRaises(TransformError) as ctx:
                        http_request(url, opener=opener, timeout=2)
                    self.assertIn("refusing", str(ctx.exception), f"{env} {url}")

    def test_http_redirect_to_ftp_is_refused(self):
        import http.server
        import threading

        from osint_transform import TransformError, http_request

        class Redirect(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                self.send_response(302)
                self.send_header("Location", "ftp://127.0.0.1:9/leak")
                self.send_header("Content-Length", "0")
                self.end_headers()

            def log_message(self, *a):
                pass

        server = http.server.HTTPServer(("127.0.0.1", 0), Redirect)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        with mock.patch.dict(os.environ, {"OSINT_ALLOW_PRIVATE_NETWORK": "1"}), mock.patch("osint_transform._DEFAULT_OPENER", None):
            os.environ.pop("OSINT_PROXY", None)
            with self.assertRaises(TransformError) as ctx:
                http_request(f"http://127.0.0.1:{server.server_port}/", timeout=5)
        self.assertIn("refusing", str(ctx.exception))


class PrivateNetworkTests(unittest.TestCase):
    """Lookups only reach public addresses unless the app allows private ones."""

    def setUp(self):
        patcher = mock.patch.dict(os.environ)
        patcher.start()
        self.addCleanup(patcher.stop)
        for key in ("OSINT_PROXY", "OSINT_ALLOW_PRIVATE_NETWORK"):
            os.environ.pop(key, None)
        opener = mock.patch("osint_transform._DEFAULT_OPENER", None)
        opener.start()
        self.addCleanup(opener.stop)

    def server(self, location=None):
        import http.server
        import threading

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                self.send_response(302 if location else 200)
                if location:
                    self.send_header("Location", location)
                self.send_header("Content-Length", "2")
                self.end_headers()
                self.wfile.write(b"ok")

            def log_message(self, *a):
                pass

        srv = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        self.addCleanup(srv.server_close)
        self.addCleanup(srv.shutdown)
        return f"http://127.0.0.1:{srv.server_port}/"

    def test_classifies_hosts(self):
        from osint_transform import PrivateAddressError, check_host

        for bad in ("127.0.0.1", "10.1.2.3", "192.168.1.1", "172.16.0.9", "169.254.169.254", "[::1]", "::ffff:10.0.0.1",
                    "fe80::1%en0", "100.64.0.1", "0.0.0.0", "localhost", "LOCALHOST.", "printer.local", "nas.lan", "db.internal"):
            with self.assertRaises(PrivateAddressError, msg=bad):
                check_host(bad)
        for ok in ("1.1.1.1", "2606:4700:4700::1111", "example.com", "localhost.example.com"):
            check_host(ok)

    def test_local_server_is_refused_unless_allowed(self):
        from osint_transform import TransformError, http_request

        url = self.server()
        with self.assertRaisesRegex(TransformError, "private network address"):
            http_request(url, timeout=5)
        os.environ["OSINT_ALLOW_PRIVATE_NETWORK"] = "1"
        self.assertEqual(http_request(url, timeout=5).text(), "ok")

    def test_redirect_to_a_private_address_is_refused(self):
        import osint_transform
        from osint_transform import TransformError, http_request

        url = self.server(location="http://10.0.0.1/admin")
        # Treat the test server's 127.0.0.1 as public so only the redirect target is private.
        real = osint_transform.is_public_address
        with mock.patch.object(osint_transform, "is_public_address", lambda a: a.startswith("127.") or real(a)):
            with self.assertRaisesRegex(TransformError, "10.0.0.1 is a local or private"):
                http_request(url, timeout=5)

    def test_names_resolving_to_private_addresses_are_refused(self):
        from osint_transform import PrivateAddressError, check_peer

        class Sock:
            closed = False

            def getpeername(self):
                return ("192.168.0.10", 80)

            def close(self):
                self.closed = True

        sock = Sock()
        with self.assertRaisesRegex(PrivateAddressError, r"rebind.example \(192.168.0.10\)"):
            check_peer(sock, "rebind.example")
        self.assertTrue(sock.closed)

    def test_whois_connections_are_checked_too(self):
        from osint_transform import TransformError, tcp_connect

        with self.assertRaisesRegex(TransformError, "private network address"):
            tcp_connect("127.0.0.1", 43, timeout=2)


class ProxyTests(unittest.TestCase):
    """End-to-end through a tiny local SOCKS5 proxy in front of a local HTTP server."""

    def setUp(self):
        import http.server
        import socket
        import socketserver
        import threading

        class Hello(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                body = b"hello via " + self.headers.get("Host", "").encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *a):
                pass

        self.web = http.server.HTTPServer(("127.0.0.1", 0), Hello)
        web_port = self.web.server_address[1]
        self.requested_hosts = []
        test = self

        class Socks(socketserver.BaseRequestHandler):
            def handle(self):
                c = self.request
                n_methods = c.recv(2)[1]
                methods = c.recv(n_methods)
                if 2 in methods:
                    c.sendall(b"\x05\x02")
                    ulen = c.recv(2)[1]
                    user = c.recv(ulen)
                    plen = c.recv(1)[0]
                    c.recv(plen)
                    test.requested_hosts.append(("user", user.decode()))
                    c.sendall(b"\x01\x00")
                else:
                    c.sendall(b"\x05\x00")
                hdr = c.recv(4)
                assert hdr[3] == 3, "client must send a hostname (remote DNS)"
                name = c.recv(c.recv(1)[0]).decode()
                port = int.from_bytes(c.recv(2), "big")
                test.requested_hosts.append((name, port))
                upstream = socket.create_connection(("127.0.0.1", web_port))
                c.sendall(b"\x05\x00\x00\x01" + bytes(4) + b"\x00\x00")
                c.settimeout(2)
                upstream.settimeout(2)
                req = c.recv(65536)
                upstream.sendall(req)
                resp = b""
                try:
                    while True:
                        chunk = upstream.recv(65536)
                        if not chunk:
                            break
                        resp += chunk
                        if b"hello via" in resp:
                            break
                except socket.timeout:
                    pass
                c.sendall(resp)
                upstream.close()

        self.socks = socketserver.ThreadingTCPServer(("127.0.0.1", 0), Socks)
        self.socks.daemon_threads = True
        for srv in (self.web, self.socks):
            threading.Thread(target=srv.serve_forever, daemon=True).start()
        import osint_transform

        osint_transform._DEFAULT_OPENER = None

    def tearDown(self):
        import osint_transform

        self.web.shutdown()
        self.socks.shutdown()
        osint_transform._DEFAULT_OPENER = None

    def test_requests_go_through_socks5_with_remote_dns(self):
        from osint_transform import http_request

        port = self.socks.server_address[1]
        with mock.patch.dict(os.environ, {"OSINT_PROXY": f"socks5h://127.0.0.1:{port}"}):
            resp = http_request("http://target.invalid:8080/")
        self.assertEqual((resp.status, resp.text()), (200, "hello via target.invalid:8080"))
        self.assertEqual(self.requested_hosts, [("target.invalid", 8080)])  # unresolved name reached the proxy

    def test_socks_username_password(self):
        from osint_transform import http_request

        port = self.socks.server_address[1]
        with mock.patch.dict(os.environ, {"OSINT_PROXY": f"socks5://case-42:x@127.0.0.1:{port}"}):
            http_request("http://target.invalid/")
        self.assertEqual(self.requested_hosts[0], ("user", "case-42"))

    def test_fails_closed_when_proxy_is_down(self):
        import socket

        from osint_transform import TransformError, http_request

        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            dead = s.getsockname()[1]
        with mock.patch.dict(os.environ, {"OSINT_PROXY": f"socks5h://127.0.0.1:{dead}"}):
            with self.assertRaises(TransformError) as ctx:
                http_request("http://target.invalid/")
        self.assertIn("unreachable", str(ctx.exception))

    def test_whois_tcp_goes_through_socks5(self):
        from osint_transform import tcp_connect

        port = self.socks.server_address[1]
        with mock.patch.dict(os.environ, {"OSINT_PROXY": f"socks5h://127.0.0.1:{port}"}):
            sock = tcp_connect("whois.target.invalid", 43)
        with sock:
            sock.sendall(b"GET / HTTP/1.0\r\nHost: whois.target.invalid\r\n\r\n")
            self.assertIn(b"hello via", sock.recv(4096) + sock.recv(4096))
        self.assertEqual(self.requested_hosts, [("whois.target.invalid", 43)])

    def test_tcp_through_http_proxy_fails_closed_when_connect_is_refused(self):
        import socket
        import threading

        from osint_transform import TransformError, tcp_connect

        srv = socket.socket()
        srv.bind(("127.0.0.1", 0))
        srv.listen(1)
        seen = []

        def refuse():
            c, _ = srv.accept()
            seen.append(c.recv(4096))
            c.sendall(b"HTTP/1.1 403 Forbidden\r\n\r\n")
            c.close()

        threading.Thread(target=refuse, daemon=True).start()
        with mock.patch.dict(os.environ, {"OSINT_PROXY": f"http://u:p@127.0.0.1:{srv.getsockname()[1]}"}):
            with self.assertRaises(TransformError) as ctx:
                tcp_connect("whois.nic.lv", 43)
        srv.close()
        self.assertIn("403", str(ctx.exception))
        self.assertTrue(seen[0].startswith(b"CONNECT whois.nic.lv:43 HTTP/1.1"))
        self.assertIn(b"Proxy-Authorization: Basic dTpw", seen[0])

    def test_dns_uses_doh_when_proxied(self):
        with mock.patch.dict(os.environ, {"OSINT_PROXY": "socks5h://127.0.0.1:9050"}):
            self.assertEqual(domain_to_dns.resolver()[1], "dns-over-https via proxy")


class ManifestTests(unittest.TestCase):
    def test_every_manifest_entry_has_a_script(self):
        with open(os.path.join(HERE, "manifest.json")) as fh:
            manifest = json.load(fh)
        ids = [t["id"] for t in manifest["transforms"]]
        self.assertEqual(len(ids), len(set(ids)))
        for t in manifest["transforms"]:
            self.assertTrue(os.path.isfile(os.path.join(HERE, t["command"][-1])), t["id"])


if __name__ == "__main__":
    unittest.main()
