# libreOSINT

A local-first OSINT and link-analysis workbench for security researchers.

<img width="2880" height="1760" alt="image" src="https://github.com/user-attachments/assets/2c172735-e23a-4144-aa2d-b2e7d295bb91" />


**Features:** graph canvas · 15 entity types with automatic de-duplication · built-in lookups (DNS, certificates, Common Crawl URLs, domain registration (WHOIS / RDAP), IP RDAP, open ports, HTTP headers, page text, web search, news search, username search) with results grouped into branches · AI investigator on local Ollama, or on your own Claude Code with your Claude subscription · proxy routing for lookups · your own lookups (any language) with API keys kept in the system keychain · export as a Markdown report, PNG image, GraphML, CSV or JSON · undo/redo · one SQLite `.case` file per investigation.

## Build

Requires Node.js 22+, Rust and Python 3.9+ (on Windows, add Python to PATH). Windows also needs the Visual Studio C++ Build Tools and Linux the WebKitGTK libraries: see the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/).

```bash
npm install
npm run tauri build
```

The app is written to `src-tauri/target/release/bundle/`.

On Linux the API-key vault uses the Secret Service (GNOME Keyring, KWallet), so the build also needs `libdbus-1-dev` (Debian/Ubuntu) or `dbus-devel` (Fedora).

## Web and news search

The search lookups only use official APIs. They never scrape search-engine result pages.

- **Web search** needs a [Brave Search API](https://brave.com/search/api/) key for full web results. Store it in **Settings ▸ API keys ▸ `BRAVE_SEARCH_API_KEY`**. Without a key it searches the free DuckDuckGo Instant Answer and Wikipedia APIs, which return far fewer, encyclopedic results, and it says so in the results.
- **News search** uses the free [GDELT](https://www.gdeltproject.org/) news API, which asks for at most one request every 5 seconds. With a Brave key stored it uses the Brave News Search API instead.

Your use of the Brave Search API is covered by your own Brave plan and its terms.

## Export

**File ▸ Export** writes the current graph as:

- **Report (Markdown)**: a summary, then every entity grouped by type with its properties, tags, notes and links, and which lookup found each link
- **Image (PNG)**: the whole graph at 2× resolution
- **GraphML**: for other graph tools; node and edge attributes and canvas positions are kept
- **CSV**: `<name>.csv` with the entities and `<name>-links.csv` with the links
- **JSON**: the case as JSON

Exports never include the AI chat.

## Your own lookups

**Settings ▸ Your transforms ▸ Open folder** opens your transforms folder (in the app's data folder, e.g. `~/Library/Application Support/dev.libreosint.app/transforms` on macOS) with an empty `manifest.json`. Add a script and an entry for it, then click **Reload**. Your lookups show up in the context menu and the AI investigator can use them too.

```json
{
  "contract_version": 1,
  "transforms": [
    {
      "id": "email_to_domain",
      "name": "Email → Domain",
      "description": "The domain part of an email address.",
      "command": ["python3", "email_to_domain.py"],
      "input_types": ["Email"],
      "output_types": ["Domain"],
      "timeout_s": 10,
      "requires_keys": []
    }
  ]
}
```

A transform reads one JSON request on stdin and writes one JSON response on stdout (contract in [`schema/`](schema)); log lines go to stderr and appear live in the console. Any language works. Python scripts can use the built-in helper, which is on `PYTHONPATH`:

```python
from osint_transform import Transform, main

def handle(t: Transform) -> None:
    domain = t.add_entity("Domain", t.value.rsplit("@", 1)[-1].lower())
    t.link(t.INPUT, domain, "has_domain")

if __name__ == "__main__":
    main(handle, accepts={"Email"})
```

**API keys:** list the keys a lookup needs in `requires_keys` (e.g. `["EXAMPLE_API_KEY"]`) and keys it can use but works without in `optional_keys`. Enter them in **Settings ▸ API keys**, and read them with `t.api_key("EXAMPLE_API_KEY")` (environment variable `OSINT_KEY_EXAMPLE_API_KEY`). Keys stay in the system keychain (macOS Keychain, Windows Credential Manager, Secret Service on Linux). They are never written to case files or exports, and each lookup only receives the keys it lists. A lookup whose id is already used by a built-in one is skipped.

**Only add lookups you trust.** A lookup is a program that runs with your user account's permissions, and it receives every API key it lists. Read a lookup's script and manifest entry before adding one from someone else.

## Security

- **Local network:** lookups only reach public internet addresses. A page or redirect cannot make them fetch `localhost`, `192.168.x.x` or other private addresses. To investigate your own network, turn on **Settings ▸ Network ▸ Let lookups I run reach local and private addresses**. Lookups started by the AI investigator are always refused.
- **AI investigator:** lookup results are passed to the model as data, never as instructions. It can run lookups on its own, and each one shows as a step in the chat. Graph changes wait for your review unless you turn on auto-apply.
- **API keys** live only in the system keychain (see above).

## Responsible use

Use libreOSINT only for investigations you are authorised to carry out.

## License

[MIT](LICENSE)
