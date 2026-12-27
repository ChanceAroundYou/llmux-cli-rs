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
                     is_active=1, codex_configured=True, balance_status='fresh', balance_provider='codex') for i in range(12)]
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
        if path == 'api/system/codex-device' and route.request.method == 'POST':
            return route.fulfill(json={'session_id': 'test-session', 'status': 'completed', 'expires_at_ms': 2000000000000})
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
    assert not any(label in page.locator('main').inner_text() for label in ('余额已更新', 'Balance updated'))
    assert requests == ['include_balance=true'], requests
    assert page.get_by_text('cached', exact=True).count() == warm
    assert len(pending) <= min(2, 12 - warm), len(pending)
    assert page.evaluate('document.documentElement.scrollWidth <= innerWidth')
    seen = set()
    def settle_pending():
        for _ in range(10):
            page.wait_for_timeout(50)
            while pending:
                route = pending.pop(0)
                seen.add(int(urlparse(route.request.url).path.split('/')[-2]))
                route.fulfill(json={'balance': {'ok': True, 'provider': 'codex', 'summary': 'loaded'}})

    settle_pending()
    if not warm:
        assert 11 not in seen, f'off-screen account loaded: {seen}'
    for account in accounts:
        page.get_by_text(account['alias'], exact=True).first.scroll_into_view_if_needed()
        settle_pending()
    assert not pending and seen == set(range(warm, 12)), seen
    assert not errors, errors
    print(f'12 accounts, {warm} reusable: 1 list + {len(seen)} balance reads')
    page.close()


def check_forms(browser, root):
    page = browser.new_page(locale='en-US', viewport={'width': 390, 'height': 850}, service_workers='block')
    page.set_default_timeout(6000)
    accounts = [dict(id=1, alias='existing', category='custom', provider_id='custom',
                     is_active=1, balance_provider='none', chat_endpoint='https://example.test/v1',
                     responses_endpoint='https://example.test/v1/responses'),
                dict(id=3, alias='codex-existing', category='codex', provider_id='codex',
                     is_active=1, balance_provider='none')]
    submitted = []
    model_refreshes = []
    def respond(route):
        url = urlparse(route.request.url)
        if url.hostname != 'localhost' or not url.path.startswith('/llmux/'):
            return route.abort()
        path = url.path.removeprefix('/llmux/')
        if path == 'api/accounts' and route.request.method == 'GET':
            return route.fulfill(json=accounts)
        if path == 'api/accounts' and route.request.method == 'POST':
            submitted.append(route.request.post_data_json)
            return route.fulfill(json={'id': 2})
        if path == 'api/accounts/1' and route.request.method == 'PUT':
            submitted.append(route.request.post_data_json)
            return route.fulfill(json={})
        if path == 'api/system/codex-device' and route.request.method == 'POST':
            return route.fulfill(json={'session_id': 'test-session', 'status': 'completed', 'expires_at_ms': 2000000000000})
        if path == 'api/models/available/stream' and route.request.method == 'GET':
            model_refreshes.append(url.query)
            return route.fulfill(status=200, headers={'content-type': 'text/event-stream'},
                                 body='event: snapshot\ndata: {"data":[],"per_account":[]}\n\nevent: account\ndata: {"account_id":3,"alias":"codex-existing","models":[]}\n\nevent: done\ndata: {"total":1}\n\n')
        if path.endswith('/balance'):
            return route.fulfill(status=422, json={})
        if path.startswith('api/'):
            return route.fulfill(json={'username': 'test'} if path == 'api/auth/me' else [])
        file = (root / ('index.html' if path == 'accounts' else path)).resolve()
        return route.fulfill(path=file) if file.is_relative_to(root) and file.is_file() else route.abort()
    page.route('**/*', respond)
    page.goto('http://localhost/llmux/accounts')
    page.get_by_text('existing', exact=True).first.wait_for()
    page.get_by_role('button', name='Add Account').click()
    form = page.locator('form:visible')
    form.locator('input[type=text]').first.fill('created')
    form.locator('input[type=password]').fill('fake-key')
    form.get_by_label('chat', exact=False).check()
    form.get_by_placeholder('https://api.example.com/v1').fill('https://created.test/v1')
    form.locator('button[type=submit]').last.click()
    page.wait_for_timeout(300)
    assert submitted[0]['alias'] == 'created' and submitted[0]['api_key'] == 'fake-key'
    assert submitted[0]['chat_endpoint'] == 'https://created.test/v1'
    page.get_by_title('Edit Account').first.click()
    form = page.locator('form:visible')
    form.get_by_role('checkbox', name='responses').uncheck()
    form.locator('button[type=submit]').last.click()
    page.wait_for_timeout(300)
    assert submitted[1]['alias'] == 'existing' and submitted[1]['chat_endpoint'] == 'https://example.test/v1'
    assert submitted[1]['responses_endpoint'] is None
    assert 'api_key' not in submitted[1] and 'balance_auth' not in submitted[1]
    page.get_by_text('existing', exact=True).first.wait_for()
    codex = page.locator('[data-account-card=\"3\"]')
    codex.get_by_title('Edit Account').click()
    page.get_by_role('button', name='Codex sign-in').click()
    page.get_by_role('button', name='Start login').click()
    page.get_by_text('Signed in', exact=True).wait_for()
    page.wait_for_timeout(250)
    assert model_refreshes == ['accounts=3&force=true'], model_refreshes
    page.get_by_role('button', name='Close', exact=True).first.click()
    assert page.locator('form:visible').count() == 1
    print('account create/edit payloads, disabled endpoint and targeted login model refresh verified')
    page.close()


if __name__ == '__main__':
    if not __debug__:
        raise RuntimeError('Assertions must be enabled')
    with sync_playwright() as pw:
        browser = pw.chromium.launch()
        for count in (12, 10, 0):
            check(browser, Path(sys.argv[1]).resolve(strict=True), count)
        check_forms(browser, Path(sys.argv[1]).resolve(strict=True))
        browser.close()
