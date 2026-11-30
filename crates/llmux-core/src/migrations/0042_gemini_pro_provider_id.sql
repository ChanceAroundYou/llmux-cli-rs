-- 0042: 修正 gemini-pro 账户的 provider 归属与默认项目。
--
-- 旧 UI/旧数据会把 category=gemini-pro 的账户写成 provider_id=custom，
-- 于是拨测按 provider_type=custom 走通用 Chat 路径，拼出
-- `/v1internal/chat/completions`（404）。category 才是唯一判据，这里把
-- provider_id 归一，避免账户列表/拨测继续拿错 provider type。
--
-- 个人 Antigravity 账户的 loadCodeAssist/onboardUser 可能返回空项目；
-- Hub 客户端用公共项目 `rising-fact-p41fc` 兜底。这个兜底由
-- `gemini_auth::load_code_assist` 在运行时完成并写回，不在迁移里预写死，
-- 以免把企业账户之后才返回的真实项目覆盖掉。

UPDATE accounts
SET provider_id = 'gemini-pro'
WHERE category = 'gemini-pro' AND provider_id != 'gemini-pro';