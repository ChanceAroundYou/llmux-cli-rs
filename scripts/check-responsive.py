#!/usr/bin/env python3
"""Measure cold route assets and rendered mock data without a server."""
import gzip
import sys
from pathlib import Path
from urllib.parse import urlparse
from playwright.sync_api import sync_playwright

WIDTHS = (320, 360, 390, 1024, 1536)


def payload(path: str):
    if path == '/api/auth/me':
        return {'username': 'test'}
    if path == '/api/models/summary':
        return {'aliases': payload('/api/models/aliases'), 'accounts': payload('/api/accounts'), 'health': [], 'aggregateAliases': []}
    if path.startswith("/api/stats/logs"):
        return {"total": 120, "logs": activity()[:50]}
    if path.startswith("/api/models/available"):
        return {"data": [{"id": f"mock-model-{i:03d}", "owned_by": "mock", "context_length": 128000} for i in range(60)], "cached_at": 1766800000, "per_account": []}
    if path.endswith("/api/models/aliases"):
        return [{"id": i, "alias": f"alias-{i:03d}", "target_model": "example-model", "provider_id": "mock"} for i in range(80)]
    if path.endswith("/api/aggregate-aliases"):
        return [{"id": i, "alias": f"group-{i:03d}", "candidates": [{"account_id": i, "model": "example-model"}], "active": 0, "last_status": [True]} for i in range(20)]
    if path.endswith("/api/accounts"):
        return [{"id": i, "alias": f"mock-account-{i:02d}", "name": f"Mock Account {i}"} for i in range(12)]
    if path.endswith("/api/dashboard"):
        return {"accounts": [{"id": i} for i in range(12)], "aliases": payload("/api/models/aliases"), "aggregateAliases": payload("/api/aggregate-aliases"), "health": [{"status": "up"}], "modelHealth": [{"model": "example-model", "success": 1, "latency": 1250, "last_checked": 1766800000000, "account_name": "Mock", "account_id": 1, "provider_id": "mock"}], "activity": {"entries": activity()[:100]}, "keysCount": 4}
    if "/api/activity?" in path:
        return {"entries": activity()[:100]}
    if path.startswith("/api/stats?") or path == "/api/stats":
        return {"summary": {"total_input": 100000, "total_output": 50000, "total_cache_read": 12000, "cache_hit_rate": 12.5, "avg_latency": 2200, "p95_latency": 6200, "avg_ttft": 400, "p95_ttft": 1100, "avg_tps": 42.4, "total_requests": 1000, "success_requests": 970, "est_cost": 12.34, "unpriced_models": 1}, "byModel": [{"model": f"mock-model-{i:03d}", "input": 1000, "output": 500, "cacheRead": 100, "cacheHitRate": 10, "requests": 100-i, "successCount": 95, "avgLatency": 1200, "avgTtft": 300, "p95Ttft": 700, "avgTps": 40, "estCost": 1.2} for i in range(30)], "byAccount": [{"id": i, "name": f"Mock account {i}", "provider": "mock", "input": 1000, "output": 500, "cacheRead": 100, "cacheHitRate": 10, "totalTokens": 1600, "requests": 100-i, "successCount": 95, "avgLatency": 1200, "avgTtft": 300, "p95Ttft": 700, "avgTps": 40, "estCost": 1.2} for i in range(20)], "timeseries": [], "granularityMs": 3600000, "byCandidate": []}
    if path.startswith("/api/activity/"):
        return {"request_body": "{}", "response_body": "{}", "chunk": "{}", "client_ip": "127.0.0.1"}
    if path.endswith("/api/keys"):
        return []
    if path.endswith("/api/models/health") or path.endswith("/api/health"):
        return []
    return {}


def activity():
    return [{"id": i, "timestamp": 1766800000000-i*1000, "model": "mock-model-with-long-name-abcdefghijklmnopqrstuvwxyz", "success": 0 if i % 17 == 0 else 1, "latency_ms": 1200+i, "error_message": "mock upstream error; keep original diagnostic", "account_name": "Mock account with a longer name", "account_id": i % 12, "input_tokens": 1200, "output_tokens": 600, "cache_tokens": 150, "ttft_ms": 350, "is_stream": 1} for i in range(120)]



def check(browser, root, route, marker):
    page = browser.new_page(locale='zh-CN', service_workers='block', viewport={'width':320,'height':900})
    errors, assets = [], []
    page.on('pageerror', lambda error: errors.append(str(error)))
    def respond(req):
        url = urlparse(req.request.url)
        if url.hostname != 'localhost' or not url.path.startswith('/llmux/'):
            return req.abort()
        path = url.path.removeprefix('/llmux/')
        if path.startswith('api/'):
            if path.endswith('/stream'):
                return req.fulfill(status=503)
            return req.fulfill(json=payload('/'+path))
        file = (root / ('index.html' if path == route else path)).resolve()
        if not file.is_relative_to(root) or not file.is_file():
            return req.abort()
        assets.append(file)
        return req.fulfill(path=file)
    page.route('**/*', respond)
    page.goto('http://localhost/llmux/'+route)
    try:
        for label in ([marker, 'mock-model-000'] if route=='models' else [marker]):
            if label!=marker:
                page.get_by_role('tab').nth(1).click(timeout=4000)
            for width in WIDTHS:
                page.set_viewport_size({'width':width,'height':900})
                page.locator('main').get_by_text(label, exact=False).first.wait_for(timeout=4500)
                page.evaluate('() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)))')
                nodes, overflow = page.evaluate("() => [document.querySelectorAll('*').length, document.documentElement.scrollWidth-innerWidth]")
                print(route,label,width,nodes,overflow,flush=True)
                assert not errors and overflow <= 1, errors
            payloads = [file.read_bytes() for file in assets]
            duplicates = len(payloads) - len(set(payloads))
            print('assets', len(assets), 'raw bytes', sum(map(len, payloads)),
                  'gzip bytes', sum(len(gzip.compress(data)) for data in payloads),
                  'duplicate payloads', duplicates)
            assert not duplicates, (route, label, assets)
    except Exception:
        print(errors,page.locator('body').inner_text()[:500]);raise
    finally:
        page.close()


if __name__ == '__main__':
    if not __debug__:
        raise RuntimeError('assertions required')
    with sync_playwright() as pw:
        browser = pw.chromium.launch()
        for route, marker in [('stats','mock-model-000'),('logs','mock-model'),('models','alias-00')]:
            check(browser,Path(sys.argv[1]).resolve(),route,marker)
        browser.close()
