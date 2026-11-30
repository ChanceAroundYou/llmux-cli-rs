import React, { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { AlertCircle, CheckCircle2, ExternalLink, Hourglass, Loader2, LogIn, RefreshCw } from 'lucide-react';
import { apiFetch } from '@/lib/api';
import { Dialog } from './Modal';
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs';

// 与后端 `routes/system/gemini_login.rs::session_json` 一对一。PKCE verifier、
// 授权码与令牌都不在响应里，也不应该出现在浏览器存储或控制台。
type SessionView = {
  session_id: string;
  account_id: number;
  account_alias: string;
  status: 'pending' | 'authorizing' | 'completed' | 'failed';
  auth_url: string;
  state: string;
  remaining_secs: number;
  expires_at_ms: number;
  message: string;
  identity?: IdentityView | null;
  plan_label?: string | null;
  project_id?: string | null;
  models?: number | null;
};

type IdentityView = { email?: string | null; name?: string | null; sub?: string | null };
type ResultView = Pick<SessionView, 'identity' | 'plan_label' | 'project_id' | 'models' | 'message'>;

const POLL_MS = 3000;

interface Props {
  isOpen: boolean;
  onClose: () => void;
  account: { id: number; alias: string } | null;
  /** 登录/导入成功后通知外层刷新账户与模型列表。 */
  onSignedIn?: (account: { id: number; alias: string }) => void;
}

const isWaiting = (s: SessionView | null) =>
  s?.status === 'pending' || s?.status === 'authorizing';

/// 后端失败响应形如 {"error": "..."} 或 {"message": "..."}；永远保留 HTTP 状态，
/// 否则 400/401/410 的区别会被一句中文提示抹掉。
const failureText = (res: Response, data: any): string => {
  const body = data?.message || (typeof data?.error === 'string' ? data.error : data?.error?.message);
  return `HTTP ${res.status}${body ? ` · ${body}` : ''}`;
};

async function postJson(path: string, body: unknown) {
  const res = await apiFetch(path, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(body),
  });
  const data = await res.json().catch(() => ({}));
  return { res, data };
}

const ResultSummary: React.FC<{ result: ResultView; title: string }> = ({ result, title }) => {
  const { t } = useTranslation();
  return (
    <div className="p-3 bg-success/10 border border-success/20 rounded-lg flex items-start gap-2 text-success text-xs">
      <CheckCircle2 size={14} className="shrink-0 mt-0.5" />
      <div className="min-w-0 space-y-1">
        <p className="font-medium">{title}</p>
        <p className="text-muted-foreground break-words">
          {t('geminiPro.login.identity', {
            email: result.identity?.email ?? '—',
            plan: result.plan_label ?? '—',
            project: result.project_id ?? '—',
          })}
        </p>
        {typeof result.models === 'number' && (
          <p className="text-muted-foreground">{t('geminiPro.login.models', { count: result.models })}</p>
        )}
        {result.message && <p className="text-muted-foreground break-words">{result.message}</p>}
      </div>
    </div>
  );
};

export const GeminiLoginDialog: React.FC<Props> = ({ isOpen, onClose, account, onSignedIn }) => {
  const { t } = useTranslation();
  const [tab, setTab] = useState<'code' | 'import'>('code');
  const [session, setSession] = useState<SessionView | null>(null);
  const [starting, setStarting] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [stateValue, setStateValue] = useState('');
  const [code, setCode] = useState('');
  const [creds, setCreds] = useState('');
  const [importResult, setImportResult] = useState<ResultView | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [now, setNow] = useState(() => Date.now());
  const sessionRef = useRef<SessionView | null>(null);
  const notifiedRef = useRef(false);

  useEffect(() => { sessionRef.current = session; }, [session]);

  // 关闭即收尾：还在等人授权的会话在这里取消，状态清空，下次打开是一次新登录。
  useEffect(() => {
    if (isOpen) return;
    const current = sessionRef.current;
    if (isWaiting(current)) {
      void postJson('/api/system/gemini-login-cancel', { session_id: current!.session_id }).catch(() => undefined);
    }
    setSession(null);
    setStarting(false);
    setSubmitting(false);
    setStateValue('');
    setCode('');
    setCreds('');
    setImportResult(null);
    setError(null);
    notifiedRef.current = false;
  }, [isOpen]);

  const refreshSession = async (id?: string) => {
    const sessionId = id ?? sessionRef.current?.session_id;
    if (!sessionId) return;
    try {
      const res = await apiFetch(`/api/system/gemini-login?session_id=${encodeURIComponent(sessionId)}`);
      const data = await res.json().catch(() => ({}));
      if (!res.ok) {
        // 会话被服务端清掉（15 分钟过期 / 重启）时没有轮询的意义了，就地收尾。
        const message = failureText(res, data);
        setError(message);
        if (res.status === 404) {
          setSession(prev => prev && isWaiting(prev) ? { ...prev, status: 'failed', message } : prev);
        }
        return;
      }
      setSession(data as SessionView);
      setNow(Date.now());
    } catch (e: any) {
      setError(e?.message || 'network error');
    }
  };

  // 浏览器只轮询自己手上的会话；后端不会替它自动推进授权码登录。
  useEffect(() => {
    const id = session?.session_id;
    if (!isOpen || !id || !isWaiting(session)) return;
    const timer = window.setInterval(() => { void refreshSession(id); }, POLL_MS);
    return () => window.clearInterval(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [isOpen, session?.session_id, session?.status]);

  // 倒计时按本地时钟走，服务端状态仍由上面的轮询刷新。
  useEffect(() => {
    if (!isOpen || !isWaiting(session)) return;
    const timer = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(timer);
  }, [isOpen, session?.status]);

  const completed = session?.status === 'completed';
  useEffect(() => {
    if (completed && account && !notifiedRef.current) {
      notifiedRef.current = true;
      onSignedIn?.(account);
    }
  }, [completed, account, onSignedIn]);

  const startLogin = async () => {
    if (!account) return;
    setError(null);
    setStarting(true);
    try {
      const { res, data } = await postJson('/api/system/gemini-login', { account_id: account.id });
      if (!res.ok) {
        setError(failureText(res, data));
        return;
      }
      setSession(data as SessionView);
      setStateValue(typeof data.state === 'string' ? data.state : '');
      setCode('');
      setImportResult(null);
      setNow(Date.now());
    } catch (e: any) {
      setError(e?.message || 'network error');
    } finally {
      setStarting(false);
    }
  };

  const completeLogin = async () => {
    if (!session || !code.trim()) return;
    setError(null);
    setSubmitting(true);
    try {
      const body: Record<string, string> = { session_id: session.session_id, code: code.trim() };
      // 后端会自己解析完整回调 URL 里的 state；空串会被当成不匹配，所以省略。
      if (stateValue.trim()) body.state = stateValue.trim();
      const { res, data } = await postJson('/api/system/gemini-login/complete', body);
      if (!res.ok) {
        setError(failureText(res, data));
        return;
      }
      setSession(data as SessionView);
      setCode('');
      setStateValue('');
    } catch (e: any) {
      setError(e?.message || 'network error');
    } finally {
      setSubmitting(false);
    }
  };

  const cancelSession = async () => {
    const current = sessionRef.current;
    if (isWaiting(current)) {
      setSubmitting(true);
      try {
        const { res, data } = await postJson('/api/system/gemini-login-cancel', { session_id: current!.session_id });
        if (!res.ok) {
          setError(failureText(res, data));
          return;
        }
        // 已取消的会话不再需要 close 清理钩子去重发一次 cancel。
        setSession(null);
      } catch (e: any) {
        setError(e?.message || 'network error');
        return;
      } finally {
        setSubmitting(false);
      }
    }
    onClose();
  };

  const importCreds = async () => {
    if (!account || !creds.trim()) return;
    setError(null);
    setSubmitting(true);
    try {
      const { res, data } = await postJson('/api/system/gemini-login/import', {
        account_id: account.id,
        oauth_creds_json: creds.trim(),
      });
      if (!res.ok) {
        setError(failureText(res, data));
        return;
      }
      setImportResult(data as ResultView);
      setCreds('');
      onSignedIn?.(account);
    } catch (e: any) {
      setError(e?.message || 'network error');
    } finally {
      setSubmitting(false);
    }
  };

  const waiting = isWaiting(session);
  const remainingSecs = session ? Math.max(0, Math.floor((session.expires_at_ms - now) / 1000)) : 0;

  return (
    <Dialog
      isOpen={isOpen}
      onClose={() => { void cancelSession(); }}
      title={`${t('geminiPro.login.title')} · ${account?.alias ?? ''}`}
      description={t('geminiPro.login.description')}
      size="md"
      closeOnOverlay={!waiting}
      footer={
        <div className="flex items-center justify-between gap-2 w-full">
          <span className="text-[11px] text-muted-foreground min-w-0">
            {(waiting || session || importResult) ? t('geminiPro.login.caution') : ''}
          </span>
          <div className="flex items-center gap-2 shrink-0">
            {waiting && (
              <Button variant="outline" size="sm" disabled={submitting} onClick={() => { void cancelSession(); }}>
                {t('geminiPro.login.cancel')}
              </Button>
            )}
            {(session || importResult || error) && (
              <Button variant={completed || importResult ? 'default' : 'outline'} size="sm" onClick={onClose}>
                {t('geminiPro.login.close')}
              </Button>
            )}
          </div>
        </div>
      }
    >
      <div className="space-y-4">
        {error && (
          <div className="p-3 bg-destructive/10 border border-destructive/20 rounded-lg flex items-start gap-2 text-destructive text-xs">
            <AlertCircle size={14} className="shrink-0 mt-0.5" />
            <div className="min-w-0 space-y-1">
              <p className="font-medium">{t('geminiPro.login.failed')}</p>
              <p className="break-words">{error}</p>
              {session && (
                <Button variant="outline" size="sm" onClick={() => { void startLogin(); }} disabled={starting}>
                  <LogIn size={14} />
                  {t('geminiPro.login.restart')}
                </Button>
              )}
            </div>
          </div>
        )}

        <Tabs value={tab} onValueChange={v => setTab(v as 'code' | 'import')}>
          <TabsList className="w-full">
            <TabsTrigger value="code" className="flex-1 text-xs">{t('geminiPro.login.tabCode')}</TabsTrigger>
            <TabsTrigger value="import" className="flex-1 text-xs">{t('geminiPro.login.tabImport')}</TabsTrigger>
          </TabsList>

          <TabsContent value="code" className="space-y-3">
            {!session && !starting && (
              <div className="space-y-3">
                <p className="text-xs text-muted-foreground leading-relaxed">{t('geminiPro.login.stepHint')}</p>
                <Button size="sm" onClick={() => { void startLogin(); }} disabled={!account}>
                  <LogIn size={14} />
                  {t('geminiPro.login.start')}
                </Button>
              </div>
            )}

            {starting && (
              <div className="flex items-center gap-2 text-xs text-muted-foreground py-2">
                <Loader2 size={14} className="animate-spin" />
                {t('geminiPro.login.starting')}
              </div>
            )}

            {session && (
              <div className="space-y-3">
                <div className="space-y-1">
                  <div className="text-[10px] uppercase tracking-wide text-muted-foreground">{t('geminiPro.login.authUrl')}</div>
                  <Button variant="outline" size="sm" asChild className="max-w-full">
                    <a href={session.auth_url} target="_blank" rel="noopener noreferrer" className="break-all">
                      <ExternalLink size={14} className="shrink-0" />
                      <span className="truncate">{t('geminiPro.login.openPage')}</span>
                    </a>
                  </Button>
                </div>

                <div className="space-y-1.5">
                  <label className="text-[10px] uppercase tracking-wide text-muted-foreground" htmlFor="gemini-login-state">
                    {t('geminiPro.login.state')}
                  </label>
                  <Input
                    id="gemini-login-state"
                    value={stateValue}
                    onChange={e => setStateValue(e.target.value)}
                    placeholder={t('geminiPro.login.statePlaceholder')}
                    className="font-mono text-xs"
                    disabled={!waiting}
                  />
                  <p className="text-[11px] text-muted-foreground">{t('geminiPro.login.stateHint')}</p>
                </div>

                <div className="space-y-1.5">
                  <label className="text-[10px] uppercase tracking-wide text-muted-foreground" htmlFor="gemini-login-code">
                    {t('geminiPro.login.code')}
                  </label>
                  <textarea
                    id="gemini-login-code"
                    value={code}
                    onChange={e => setCode(e.target.value)}
                    rows={3}
                    disabled={!waiting || submitting}
                    placeholder={t('geminiPro.login.codePlaceholder')}
                    className="w-full rounded-md border border-input bg-background px-3 py-2 text-xs font-mono resize-y"
                  />
                </div>

                <div className="flex items-center justify-between gap-2 flex-wrap">
                  <div className="flex items-center gap-2 text-xs text-muted-foreground min-w-0">
                    {waiting ? (
                      <Hourglass size={14} className="shrink-0" />
                    ) : completed ? (
                      <CheckCircle2 size={14} className="shrink-0 text-success" />
                    ) : (
                      <AlertCircle size={14} className="shrink-0 text-destructive" />
                    )}
                    <span className="min-w-0">
                      {t(`geminiPro.login.status.${session.status}`)}
                      {waiting && ` · ${t('geminiPro.login.expiresIn', { seconds: remainingSecs })}`}
                    </span>
                  </div>
                  <div className="flex items-center gap-2 shrink-0">
                    <Button variant="ghost" size="sm" onClick={() => { void refreshSession(); }} title={t('geminiPro.login.refresh')}>
                      <RefreshCw size={14} />
                      {t('geminiPro.login.refresh')}
                    </Button>
                    {waiting && (
                      <Button size="sm" onClick={() => { void completeLogin(); }} disabled={!code.trim() || submitting}>
                        {submitting ? <Loader2 size={14} className="animate-spin" /> : <LogIn size={14} />}
                        {t('geminiPro.login.submit')}
                      </Button>
                    )}
                  </div>
                </div>

                {session.status === 'failed' && session.message && (
                  <div className="p-3 bg-destructive/10 border border-destructive/20 rounded-lg text-destructive text-xs break-words">
                    {session.message}
                  </div>
                )}
                {completed && <ResultSummary result={session} title={t('geminiPro.login.completed')} />}
                {session.status === 'failed' && (
                  <Button variant="outline" size="sm" onClick={() => { void startLogin(); }} disabled={starting}>
                    <LogIn size={14} />
                    {t('geminiPro.login.restart')}
                  </Button>
                )}
              </div>
            )}
          </TabsContent>

          <TabsContent value="import" className="space-y-3">
            <p className="text-xs text-muted-foreground leading-relaxed">{t('geminiPro.login.importHint')}</p>
            <textarea
              value={creds}
              onChange={e => setCreds(e.target.value)}
              rows={8}
              placeholder={t('geminiPro.login.importPlaceholder')}
              className="w-full rounded-md border border-input bg-background px-3 py-2 text-xs font-mono resize-y"
            />
            <Button size="sm" onClick={() => { void importCreds(); }} disabled={!creds.trim() || submitting || !account}>
              {submitting ? <Loader2 size={14} className="animate-spin" /> : <LogIn size={14} />}
              {t('geminiPro.login.importSubmit')}
            </Button>
            {importResult && <ResultSummary result={importResult} title={t('geminiPro.login.importCompleted')} />}
          </TabsContent>
        </Tabs>
      </div>
    </Dialog>
  );
};
