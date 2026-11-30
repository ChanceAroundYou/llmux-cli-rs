-- Google AI Pro（Gemini CLI 订阅）账户：独立凭据列与 Code Assist 项目 id。
-- 凭据整份 JSON 以 master.key AES-GCM 密文保存；access_token 另镜像到 api_key
-- （它本来就是加密列，现有账户加载路径会自动解密），刷新时两条一起写。
-- 项目 id 不是凭据，单独存明文，避免为了构造上游请求再改 Account 结构。

ALTER TABLE accounts ADD COLUMN gemini_auth_json TEXT;
ALTER TABLE accounts ADD COLUMN gemini_project TEXT NOT NULL DEFAULT '';

INSERT OR IGNORE INTO providers (id, name, type)
VALUES ('gemini-pro', 'Google AI Pro (Gemini CLI)', 'gemini');
