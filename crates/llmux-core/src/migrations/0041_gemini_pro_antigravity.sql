-- gemini-pro 从已退役的 Gemini CLI / Code Assist 通道迁到 Antigravity。
-- 上游主机、请求身份和模型目录都变了；存量账户的固定端点还指向旧主机，
-- 页面会继续展示一个不会再被使用的地址。这里只改展示字段，运行时真实 URL
-- 由 `code_assist::build_request` 使用 `ANTIGRAVITY_BASE` 构造。
--
-- 无 WHERE 的 UPDATE 幂等，重复启动重跑无害。
UPDATE providers SET name = 'Google AI Pro (Antigravity)'
WHERE id = 'gemini-pro';

UPDATE accounts SET
    base_url = 'https://daily-cloudcode-pa.googleapis.com/v1internal',
    chat_endpoint = 'https://daily-cloudcode-pa.googleapis.com/v1internal'
WHERE category = 'gemini-pro';