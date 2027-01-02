# Internet and browser setup

Open **Settings → Connections → Internet & browser**. You can ask Octipus to
find public information, read a link or compare several pages. Only administrators
can run the live capability check. A saved configuration alone does not prove a
provider is reachable.

| Task | Direct Rust server | Docker installation |
| --- | --- | --- |
| Search public information | Built in | Built in |
| Read HTML, text, Markdown, JSON or XML | Built in | Built in |
| Read public PDFs | Install Poppler’s `pdftotext` on the server | Included in the image |
| Interact with a website or render JavaScript | Install Chrome or Chromium on the server | Chromium is included in the image |
| Use an existing personal sign-in | Optional [browser extension](BROWSER-EXTENSION.md) | Same extension |
| Use a shared search service | Optional SearXNG endpoint | Same endpoint or optional Compose service |

## Direct installation on a work PC

Start the Rust server normally with internet access. You do not need Docker,
Node, Playwright, a browser extension or an API key to search and read articles.
Try asking “Find the official Rust documentation and read the installation page.”

Interactive sites need Chrome or Chromium on the server. Octipus checks system
executables and installed Playwright caches. To choose another executable, set
`OCTIPUS_CHROMIUM_PATH` to an absolute path and restart the server. The
administrator check launches a sandboxed browser. If a browser cannot start,
public HTTP reading remains available. Check with your administrator if your
machine blocks browser processes. Keep Chromium's sandbox enabled.

## Reading reports

Ask “Read this linked annual report and cite the source.” For public PDF
links, Octipus reads the text layer of the first 50 pages. The input limit is
4 MiB and the extracted text limit is 1 MiB. Long answers may also be clipped
to the requested length. Check the original before treating an excerpt as a
complete report. Image-only scans need OCR and encrypted files may be unreadable.

On a direct installation, make sure `pdftotext -v` works under the account that
runs Octipus. On Debian or Ubuntu, install `poppler-utils` and `util-linux` for this feature.
Two PDF readers can run at a time with a 15-second timeout. Linux uses
`prlimit` to cap each reader at 512 MiB of address space and 12 CPU seconds.
Other platforms rely on host memory controls.
Ordinary search and HTML reading work without Poppler.

## Choosing where queries go

With no configuration, Octipus queries [Mwmbl](https://developer.mwmbl.org/) over HTTPS. Public search
providers can throttle or challenge automated clients. For predictable coverage
on a managed network, set an approved provider in the server environment and restart.

1. `SEARXNG_URL` selects an existing SearXNG service, including a remote one.
   Enable JSON output in the service. Optionally set `SEARXNG_ENGINES` to
   comma-separated full engine names. If you previously relied on implicit
   localhost discovery, set `SEARXNG_URL=http://localhost:8888` explicitly.
2. `OCTIPUS_BRAVE_SEARCH_KEY` enables [Brave Search](https://api-dashboard.search.brave.com/documentation/services/web-search).
   It uses your provider account and quota. The key stays on the server.
3. Otherwise the server uses Mwmbl, with DuckDuckGo as the HTTP fallback. Date filters skip Mwmbl. If available, Chromium can also
   search Google and DuckDuckGo. For an unrestricted query, the final
   encyclopedia fallback is labelled as limited coverage. A challenge or
   inaccessible page is not evidence that a fact is absent.

**Privacy.** Providers receive search terms. Set `OCTIPUS_SEARCH_FALLBACK=off`
to keep queries on the first configured provider, or Mwmbl alone when none
is configured. Search engine selection on SearXNG applies only to that service.
Avoid including confidential data in queries. Opening a result contacts the
publisher separately. Web results are untrusted content.

## Docker installation

The standard Compose deployment works without a search sidecar. Inside the
container, localhost refers to that container. Use a reachable address for an
existing SearXNG service. To add an internal JSON-enabled SearXNG service instead,
run the following from the repository with your normal installation environment.

```sh
docker compose -f docker-compose.yml -f docker-compose.search.yml up -d
```

Use the same file pair for subsequent upgrades and shutdown. The search service
publishes no host port. Its temporary configuration and random secret are
recreated when it starts. An explicit `SEARXNG_URL` overrides the internal URL.
If browser startup fails because the container runtime blocks Chromium's
sandbox, public search and article reading still work.

## Reading and checking sources

Search returns snippets. Ask the agent to read the underlying pages before
relying on them. Search supports a day, week, month or year freshness window.
Page reading can compare up to eight URLs per call with a separate result for
each source. Standard reads extract the main article. Ask to render a page when
its content depends on JavaScript. Some sites require sign-in, user verification
or the extension. Access rules and approvals still apply.
