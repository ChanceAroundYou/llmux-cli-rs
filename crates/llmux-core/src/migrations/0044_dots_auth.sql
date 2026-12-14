-- Dot（ChatGPT Dot 云后端）原生账户：凭据三元组单独成列。
-- accessToken 镜像进 api_key（加密列，现有加载路径自动解密），
-- 本列存 accessToken/refreshToken/accountId 的整份 JSON（原文，与 codex_auth_json 同惯例）。
ALTER TABLE accounts ADD COLUMN dots_auth_json TEXT;
