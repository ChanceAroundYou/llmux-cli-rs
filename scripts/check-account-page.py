"""Offline smoke test for a built /llmux/ UI. Requires Python Playwright + Chromium."""
from pathlib import Path
import sys
import time
from urllib.parse import urlparse

from playwright.sync_api import sync_playwright


def check(browser, root, warm):
    page = browser.new_page(locale='zh-CN', viewport={'width': 360, 'height': 850},
                            service_workers='block')
    page.set_default_timeout(6000)
    pending, requests, errors = [], [], []
    page.on('pageerror', lambda error: errors.append(str(error)))
    accounts = [dict(id=i, alias=f'local-{i}', category='codex', provider_id='codex',
                     is_active=1, codex_configured=True, balance_provider='codex') for i in range(12)]
    now = int(time.time() * 1000)
    for account in accounts[:warm]:
        account['balance_snapshot'] = dict(valid_until_ms=now + 60000, balance=dict(
            provider='codex', ok=True, summary='cached', cached_at=now))

    def respond(route):
        url = urlparse(route.request.url)
        if url.hostname != 'localhost' or not url.path.startswith('/llmux/'):
            return route.abort()
        path = url.path.removeprefix('/llmux/')
        if path == 'api/accounts':
            requests.append(url.query)
            return route.fulfill(json=accounts if url.query == 'include_balance=true' else [])
        if path.endswith('/balance'):
            pending.append(route)
            return
        if path.startswith('api/'):
            return route.fulfill(json={'username': 'test'} if path == 'api/auth/me' else [])
        file = (root / ('index.html' if path == 'accounts' else path)).resolve()
        if file.is_relative_to(root) and file.is_file():
            return route.fulfill(path=file)
        return route.abort()

    page.route('**/*', respond)
    page.goto('http://localhost/llmux/accounts')
    page.get_by_text('local-0', exact=True).first.wait_for()
    page.wait_for_timeout(250)
    assert requests == ['include_balance=true'], requests
    assert page.get_by_text('cached', exact=True).count() == warm
    assert len(pending) == min(2, 12 - warm), len(pending)
    assert page.evaluate('document.documentElement.scrollWidth <= innerWidth')
    if not warm:
        page.get_by_label('刷新余额', exact=True).last.click()
    seen = set()
    for i in range(12 - warm):
        for _ in range(100):
            if pending:
                break
            page.wait_for_timeout(20)
        assert 0 < len(pending) <= 2
        route = pending.pop(0)
        if not warm and i == 2:
            assert route.request.url.endswith('/11/balance?force=true')
        seen.add(int(urlparse(route.request.url).path.split('/')[-2]))
        route.fulfill(json={'balance': {'ok': True, 'provider': 'codex', 'summary': 'loaded'}})
    page.wait_for_timeout(150)
    assert not pending and seen == set(range(warm, 12)), seen
    assert not errors, errors
    print(f'12 accounts, {warm} reusable: 1 list + {len(seen)} balance reads')
    page.close()


if __name__ == '__main__':
    if not __debug__:
        raise RuntimeError('Assertions must be enabled')
    with sync_playwright() as pw:
        browser = pw.chromium.launch()
        for count in (12, 10, 0):
            check(browser, Path(sys.argv[1]).resolve(strict=True), count)
        browser.close()
