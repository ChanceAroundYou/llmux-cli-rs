#!/usr/bin/env python3
"""把 dots2api 的凭据三元组迁移进 llmux 账户的 dots_auth_json。

来源：dots2api-data 的 SQLite（accounts.credentials，AES-256-GCM：
base64(iv(12) || tag(16) || ciphertext)，key = master.key 原始 32 字节）。
目标：llmux 账户（category=dots）的 dots_auth_json 列 = 原凭据 JSON
（保留 accessToken/refreshToken/accountId/idToken/expiresAt 等全部字段）。

默认 dry-run：只打印凭据结构（字段名与长度）和将执行的动作，不写任何东西、
不打印密钥。真写加 --apply。两种写入方式二选一：
  方式 A（推荐）：--via-api + --llmux-url/--username/--password
    走 llmux 会话登录 + PUT /api/accounts/:id，服务端负责加密 access_token
    镜像进 api_key，脚本不需要 llmux 的 master.key。
  方式 B：--llmux-db + --llmux-master-key
    直写 SQLite；access_token 镜像进 api_key 时按 llmux crypto.rs 的格式
    （scrypt Params::recommended() (log_n=17,r=8,p=1) 派生，`v1:salt:nonce:ct`
    的 AES-256-GCM）加密，等价于服务端 encrypt_api_key 的结果。

用法示例：
  python3 scripts/migrate_dots_creds.py --account-id <llmux账户id>           # 预演
  python3 scripts/migrate_dots_creds.py --account-id <id> --apply \
      --via-api --llmux-url https://openwrt.xiaokubao.space/llmux \
      --username <user> --password <pass>
"""
import argparse
import base64
import json
import os
import sqlite3
import sys


def dots2api_decrypt(row_b64: str, key: bytes) -> dict:
    from cryptography.hazmat.primitives.ciphers.aead import AESGCM

    sealed = base64.b64decode(row_b64)
    iv, tag, body = sealed[:12], sealed[12:28], sealed[28:]
    plain = AESGCM(key).decrypt(iv, body + tag, None)
    return json.loads(plain.decode("utf-8"))


def llmux_encrypt_api_key(plaintext: str, master_key: str) -> str:
    """复刻 llmux-core crypto::encrypt_api_key（scrypt recommended 参数）。

    仅供方式 B（直写 DB）。Rust 的 Params::recommended() = (log_n=17, r=8, p=1)。
    """
    from cryptography.hazmat.primitives.ciphers.aead import AESGCM
    from cryptography.hazmat.primitives.kdf.scrypt import Scrypt

    salt, nonce = os.urandom(16), os.urandom(12)
    key = Scrypt(salt=salt, length=32, n=2**17, r=8, p=1).derive(master_key.encode())
    ct = AESGCM(key).encrypt(nonce, plaintext.encode(), None)
    enc = lambda b: base64.b64encode(b).decode().rstrip("=")
    return f"v1:{enc(salt)}:{enc(nonce)}:{enc(ct)}"


def via_api(base_url: str, username: str, password: str, account_id: int, auth_json: str, access_token: str) -> None:
    import urllib.request
    from http.cookiejar import CookieJar

    opener = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(CookieJar()))
    base = base_url.rstrip("/")
    req = urllib.request.Request(
        f"{base}/api/auth/login",
        data=json.dumps({"username": username, "password": password}).encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with opener.open(req, timeout=30) as resp:  # noqa: S310 - 用户自备的内网地址
        if resp.status != 200:
            raise SystemExit(f"login failed: HTTP {resp.status}")
    body = {"category": "dots", "dots_auth_json": auth_json, "api_key": access_token}
    req = urllib.request.Request(
        f"{base}/api/accounts/{account_id}",
        data=json.dumps(body).encode(),
        headers={"Content-Type": "application/json"},
        method="PUT",
    )
    with opener.open(req, timeout=60) as resp:
        payload = json.loads(resp.read().decode())
    if not payload.get("success"):
        raise SystemExit(f"PUT failed: {payload!r}")
    print(f"via-api: 已写入 llmux 账户 {account_id}（category=dots，api_key 镜像已由服务端加密）")


def direct_db(db_path: str, master_key: str, account_id: int, auth_json: str, access_token: str) -> None:
    cipher = llmux_encrypt_api_key(access_token, master_key)
    con = sqlite3.connect(db_path)
    try:
        cur = con.execute(
            "UPDATE accounts SET category='dots', dots_auth_json=?, api_key=? WHERE id=?",
            (auth_json, cipher, account_id),
        )
        if cur.rowcount != 1:
            raise SystemExit(f"目标账户 {account_id} 不存在或未更新（rowcount={cur.rowcount}）")
        con.commit()
    finally:
        con.close()
    print(f"direct-db: 已写入 llmux 账户 {account_id}（category=dots，api_key 已按 llmux 格式加密）")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--dots2api-db", default=os.path.expanduser("~/projects/dots2api-data/dots2api.sqlite"))
    ap.add_argument("--dots2api-key", default=os.path.expanduser("~/projects/dots2api-data/master.key"))
    ap.add_argument("--account-id", type=int, required=True, help="llmux 目标账户 id")
    ap.add_argument("--apply", action="store_true", help="真写（缺省为预演）")
    ap.add_argument("--via-api", action="store_true", help="经 llmux API 写入（推荐）")
    ap.add_argument("--llmux-url", default="")
    ap.add_argument("--username", default="")
    ap.add_argument("--password", default="")
    ap.add_argument("--llmux-db", default="")
    ap.add_argument("--llmux-master-key", default="")
    args = ap.parse_args()

    key = open(args.dots2api_key, "rb").read()
    if len(key) != 32:
        print(f"master.key 长度 {len(key)} != 32，拒绝继续", file=sys.stderr)
        return 2
    con = sqlite3.connect(f"file:{args.dots2api_db}?mode=ro", uri=True)
    rows = con.execute("SELECT credentials FROM accounts").fetchall()
    con.close()
    if len(rows) != 1:
        print(f"dots2api accounts 有 {len(rows)} 行，预期恰好 1 行，拒绝猜测", file=sys.stderr)
        return 2
    creds = dots2api_decrypt(rows[0][0], key)
    for field in ("accessToken", "refreshToken", "accountId"):
        if not creds.get(field):
            print(f"凭据缺字段 {field}，拒绝迁移", file=sys.stderr)
            return 2
    print("凭据结构（只看字段名与长度，不打印值）:")
    for k, v in creds.items():
        print(f"  {k}: {'len=' + str(len(str(v))) if isinstance(v, str) else v!r}")

    auth_json = json.dumps(creds, ensure_ascii=False, separators=(",", ":"))
    access_token = creds["accessToken"]
    if not args.apply:
        print(f"[dry-run] 将把该凭据写入 llmux 账户 {args.account_id} 的 dots_auth_json"
              "（category=dots，accessToken 镜像进 api_key）。加 --apply 与 --via-api/--llmux-db 真写。")
        return 0
    if args.via_api:
        if not (args.llmux_url and args.username and args.password):
            print("--via-api 需要 --llmux-url/--username/--password", file=sys.stderr)
            return 2
        via_api(args.llmux_url, args.username, args.password, args.account_id, auth_json, access_token)
    elif args.llmux_db:
        if not args.llmux_master_key:
            print("直写方式需要 --llmux-master-key", file=sys.stderr)
            return 2
        direct_db(args.llmux_db, args.llmux_master_key, args.account_id, auth_json, access_token)
    else:
        print("真写必须二选一：--via-api 或 --llmux-db", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
