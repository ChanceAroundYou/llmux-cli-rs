-- 0043: 丢弃 gemini-pro 账户的旧模型清单缓存。
--
-- 旧版把镜像的静态 Gemini 4 目录写进了 account_model_cache；其中
-- `gemini-4-hydrogen` 等 id 对当前账户实际是 disabled，用户照着点会 404。
-- 模型清单改为账户级 `:fetchAvailableModels` 后，清掉这些行让下一次加载重抓。
-- 迁移每次启动都重放，因此每次重启都会让订阅账户的模型缓存失效一次，
-- 这是可接受的（启动后第一次模型页加载会重新填充）。

DELETE FROM account_model_cache
WHERE account_id IN (SELECT id FROM accounts WHERE category = 'gemini-pro');