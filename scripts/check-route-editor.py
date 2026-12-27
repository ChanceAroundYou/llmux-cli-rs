"""Browser contract checks for route editor behavior using a local fake API."""
from pathlib import Path
import sys
from urllib.parse import urlparse
from playwright.sync_api import sync_playwright

ALIASES = [{"id": 10, "alias": "ordinary-old", "target_model": "model-a", "provider_id": "openai",
            "account_ids": "[1]", "first_byte_timeout_secs": 45}]
AGGS = [{"id": 20, "alias": "aggregate-old", "upstream_api": "default", "interval_secs": 180,
         "first_byte_timeout_secs": 60, "adaptive_split": False,
         "candidates": [{"account_id": 1, "model": "model-a"}]}]
ACCOUNTS = [{"id": 1, "alias": "acct-one", "provider_id": "openai", "is_active": 1,
             "balance_status": "fresh", "chat_endpoint": "/chat", "responses_endpoint": "/responses",
             "category": "custom"}]
MODEL_EVENT_STREAM = ('event: snapshot\ndata: {"data":[{"id":"model-a","owned_by":"acct-one","disabled":false}],"per_account":[]}\n\n'
                      'event: done\ndata: {"total":1}\n\n')


def run(browser, root):
    page = browser.new_page(locale="en-US", service_workers="block", viewport={"width": 1280, "height": 1000})
    page.set_default_timeout(7000)
    calls, errors = [], []
    page.on("pageerror", lambda exc: errors.append(str(exc)))

    def respond(route):
        url = urlparse(route.request.url)
        if url.hostname != "localhost" or not url.path.startswith("/llmux/"):
            return route.abort()
        path, method = url.path.removeprefix("/llmux/"), route.request.method
        if path.startswith("api/"):
            data = route.request.post_data_json if method == "POST" and route.request.post_data else None
            calls.append((method, path, data))
            if path == "api/auth/me": return route.fulfill(json={"username": "test"})
            if path == "api/settings": return route.fulfill(json={})
            if path == "api/models/summary": return route.fulfill(json={"aliases": ALIASES, "aggregateAliases": AGGS, "accounts": ACCOUNTS, "health": []})
            if path == "api/accounts": return route.fulfill(json=ACCOUNTS)
            if path == "api/models/aliases":
                if method == "POST":
                    if data.get("alias") == "ordinary-rejected": return route.fulfill(status=409, json={"code":"alias_name_taken", "error":"taken", "existing_id":99})
                    if data.get("alias") == "shared-aggregate":
                        if data.get("confirm"): return route.fulfill(json={"id": data.get("id", 30)})
                        return route.fulfill(status=409, json={"conflict":"aggregate", "error":"cross-kind"})
                    if data.get("alias") == "aggregate-old": return route.fulfill(json={"id": 30})
                    return route.fulfill(json={"id": data.get("id", 30)})
                return route.fulfill(json=ALIASES)
            if path == "api/aggregate-aliases":
                if method == "POST":
                    if data.get("alias") == "ordinary-old":
                        if data.get("confirm"): return route.fulfill(json={"notes": []})
                        return route.fulfill(status=409, json={"conflict":"ordinary", "error":"cross-kind"})
                    return route.fulfill(json={"notes": []})
                return route.fulfill(json=AGGS)
            if path == "api/models/available/stream":
                return route.fulfill(status=200, headers={"content-type":"text/event-stream"}, body=MODEL_EVENT_STREAM)
            if path in ("api/models/health", "api/health"): return route.fulfill(json=[])
            return route.fulfill(json=[])
        file = (root / ("index.html" if path == "models" else path)).resolve()
        return route.fulfill(path=file) if file.is_relative_to(root) and file.is_file() else route.abort()

    page.route("**/*", respond)
    page.goto("http://localhost/llmux/models")
    page.get_by_role("tab", name="Routes").wait_for()
    page.get_by_text("ordinary-old", exact=True).wait_for()
    assert not any(p.startswith("api/models/available") for _, p, _ in calls), calls
    page.get_by_role("tab", name="Model catalog").click()
    page.get_by_text("model-a", exact=True).wait_for()
    stream_calls = [c for c in calls if c[1] == "api/models/available/stream"]
    assert len(stream_calls) == 1, stream_calls
    # The live stream must satisfy snapshot readers: no extra non-stream catalog fetch.
    assert not any(p == "api/models/available" for _, p, _ in calls), calls
    page.get_by_role("tab", name="Routes").click()

    # Ordinary rename posts the original ID and has no delete-first request.
    page.get_by_text("ordinary-old", exact=True).click()
    editor = page.locator("form").last
    editor.wait_for(state="visible")
    editor.locator("input").first.fill("ordinary-renamed")
    # Stored 45s timeout is surfaced in the preview; protocol is automatic, not selectable.
    assert page.get_by_text("Effective first-byte timeout: 45s", exact=False).count() == 1
    assert page.get_by_text("Upstream protocol: automatic per candidate", exact=False).count() == 1
    protocol_options = editor.locator("select option").evaluate_all(
        "els => els.filter(el => /^(chat|responses|messages|default)$/i.test(el.textContent.trim())).map(el => el.textContent.trim())")
    assert protocol_options == [], protocol_options
    before = len(calls)
    editor.locator("button[type=submit]").click()
    editor.wait_for(state="hidden")
    posted = [d for m, p, d in calls[before:] if m == "POST" and p == "api/models/aliases"]
    assert len(posted) == 1 and posted[0]["id"] == 10 and posted[0]["alias"] == "ordinary-renamed", posted
    assert posted[0]["first_byte_timeout_secs"] == 45, posted
    assert "upstream_api" not in posted[0], posted
    assert not any(m == "DELETE" for m, _, _ in calls), calls

    # 409 name-taken: editor keeps the rejected edits and exactly one POST went out.
    # Product gap (verified 2026-12-27): the specific nameTakenNotice set at
    # RouteEditor.tsx:333 only renders inside the aggregate branch (saveNotice at
    # line 942), so an ordinary 409 surfaces solely via the global banner. Once the
    # notice renders in ordinary mode, replace the banner wait below with:
    #   editor.get_by_text('Alias "ordinary-rejected" is already used by another alias (#99).'
    #                      ' Choose another name or delete that route first.', exact=True).wait_for()
    page.get_by_text("ordinary-old", exact=True).click()
    editor = page.locator("form").last
    editor.locator("input").first.fill("ordinary-rejected")
    before = len(calls)
    editor.locator("button[type=submit]").click()
    page.get_by_text("Refresh failed: taken", exact=True).wait_for()
    assert editor.locator("input").first.input_value() == "ordinary-rejected"
    assert len([c for c in calls[before:] if c[0] == "POST" and c[1] == "api/models/aliases"]) == 1

    # Aggregate rename carries id, interval, timeout and candidates without protocol override.
    page.get_by_role("button", name="Close", exact=True).last.click()
    page.get_by_text("aggregate-old", exact=True).click(force=True)
    editor = page.locator("form").last
    editor.wait_for(state="visible")
    editor.locator("input").first.fill("aggregate-renamed")
    before = len(calls)
    editor.locator("button[type=submit]").click()
    editor.wait_for(state="hidden")
    posted = [d for m, p, d in calls[before:] if m == "POST" and p == "api/aggregate-aliases"]
    assert len(posted) == 1, posted
    agg_body = posted[0]
    assert agg_body["id"] == 20 and agg_body["alias"] == "aggregate-renamed", agg_body
    assert agg_body["interval_secs"] == 180 and agg_body["first_byte_timeout_secs"] == 60, agg_body
    assert "upstream_api" not in agg_body, agg_body
    assert agg_body["candidates"] and "upstream_api" not in agg_body["candidates"][0], agg_body
    assert all("upstream_api" not in candidate for candidate in agg_body["candidates"]), agg_body

    # AddMenu switches strategy and the editor reflects strategy/preview.
    page.get_by_role("button", name="Add route").click()
    page.get_by_label("Alias Name").fill("menu-adaptive")
    page.get_by_role("radio", name="Adaptive").check()
    page.get_by_role("button", name="Configure targets").click()
    editor = page.locator("form").last
    editor.wait_for(state="visible")
    assert editor.get_by_role("radio", name="Adaptive").get_attribute("aria-checked") == "true"
    assert page.get_by_text("Static route preview", exact=False).count() == 1
    account_options = editor.locator("select option").all_text_contents()
    assert "[openai] acct-one" in account_options, account_options
    assert not any("fresh" in text or "balance" in text.lower() for text in account_options), account_options
    page.get_by_role("button", name="Close", exact=True).last.click()

    # Ordinary -> aggregate confirmation, then accepted retry sends confirm=true and same ID.
    page.get_by_text("ordinary-old", exact=True).click(force=True)
    editor = page.locator("form").last
    editor.wait_for(state="visible")
    editor.locator("input").first.fill("shared-aggregate")
    before = len(calls)
    editor.locator("button[type=submit]").click()
    page.get_by_role("button", name="Confirm overwrite").wait_for()
    page.get_by_role("button", name="Confirm overwrite").click()
    editor.wait_for(state="hidden")
    posts = [d for m, p, d in calls[before:] if m == "POST" and p == "api/models/aliases"]
    assert len(posts) == 2 and posts[0]["id"] == posts[1]["id"] == 10, posts
    assert "confirm" not in posts[0] and posts[1].get("confirm") is True, posts
    assert not any(m == "DELETE" for m, _, _ in calls), calls

    # Aggregate -> ordinary confirmation in reverse, then accepted retry sends confirm=true and same ID.
    page.get_by_text("aggregate-old", exact=True).click(force=True)
    editor = page.locator("form").last
    editor.wait_for(state="visible")
    editor.locator("input").first.fill("ordinary-old")
    before = len(calls)
    editor.locator("button[type=submit]").click()
    page.get_by_role("button", name="Confirm overwrite").wait_for()
    page.get_by_role("button", name="Confirm overwrite").click()
    editor.wait_for(state="hidden")
    posts = [d for m, p, d in calls[before:] if m == "POST" and p == "api/aggregate-aliases"]
    assert len(posts) == 2 and posts[0]["id"] == posts[1]["id"] == 20, posts
    assert "confirm" not in posts[0] and posts[1].get("confirm") is True, posts
    assert posts[1]["interval_secs"] == 180 and posts[1]["first_byte_timeout_secs"] == 60, posts[1]
    assert not any(m == "DELETE" for m, _, _ in calls), calls

    # Cold open after a reload: the editor itself starts the catalog SSE — exactly one,
    # no extra snapshot fetch, and never re-streamed within this page session.
    before_reload = len(calls)
    page.reload()
    page.get_by_role("tab", name="Routes").wait_for()
    page.get_by_text("ordinary-old", exact=True).wait_for()
    page.get_by_role("button", name="Add route").click()
    page.get_by_label("Alias Name").fill("cold-open")
    page.get_by_role("button", name="Configure targets").click()
    editor = page.locator("form").last
    editor.wait_for(state="visible")
    new_calls = calls[before_reload:]
    assert len([c for c in new_calls if c[1] == "api/models/available/stream"]) == 1, new_calls
    assert not any(p == "api/models/available" for _, p, _ in calls), calls
    page.get_by_role("button", name="Close", exact=True).last.click()
    assert not errors, errors
    print("route browser contracts: lazy catalog SSE (cold + warm, single stream, no snapshot), "
          "ID-safe saves, 409 retention, timeout/protocol display, AddMenu, both overwrite directions, no DELETE")
    page.close()


if __name__ == "__main__":
    if not __debug__: raise RuntimeError("assertions required")
    with sync_playwright() as pw:
        browser = pw.chromium.launch()
        run(browser, Path(sys.argv[1]).resolve(strict=True))
        browser.close()
