/** 后端 HTTP 封装。所有请求都同源（开发时由 Vite 把 /api 代理到 moid）。 */

export class ApiError extends Error {
  constructor(
    public status: number,
    public code: string,
    message: string,
    /** 后端附带的结构化信息（例如价差超阈值时两边的价格）。从不包含机密 */
    public details?: Record<string, unknown>,
  ) {
    super(message);
    this.name = 'ApiError';
  }
}

/** 后端连不上（没启动 / 被防火墙挡了）。和「后端返回了错误」区分开，页面会给出启动提示 */
export class BackendDownError extends Error {
  constructor() {
    super('无法连接后端');
    this.name = 'BackendDownError';
  }
}

/** 后端回 401 `unauthenticated`（会话过期 / 被踢 / 重启过）时发的全局事件，AuthProvider 听到后回到登录页 */
export const UNAUTHENTICATED_EVENT = 'moi:unauthenticated';

async function request<T>(method: string, path: string, body?: unknown): Promise<T> {
  let res: Response;
  try {
    res = await fetch(path, {
      method,
      // 后端要求所有改状态的请求都是 application/json（防跨站表单提交），没有请求体也一样
      headers: method === 'GET' ? undefined : { 'content-type': 'application/json' },
      body: method === 'GET' ? undefined : JSON.stringify(body ?? {}),
      cache: 'no-store',
    });
  } catch {
    throw new BackendDownError();
  }
  const text = await res.text();
  let json: unknown = null;
  try {
    json = text ? JSON.parse(text) : null;
  } catch {
    /* 不是 JSON：多半是 Vite 在后端不可达时返回的代理错误页 */
  }
  if (!res.ok) {
    const err = (json as { error?: { code?: string; message?: string; details?: Record<string, unknown> } } | null)?.error;
    // Vite 代理在后端没起来时会回 500 / 502 / 504 且没有 JSON 体
    if (!err && res.status >= 500) throw new BackendDownError();
    if (res.status === 401 && err?.code === 'unauthenticated') window.dispatchEvent(new Event(UNAUTHENTICATED_EVENT));
    throw new ApiError(res.status, err?.code ?? 'http_error', err?.message ?? `请求失败（HTTP ${res.status}）`, err?.details);
  }
  return json as T;
}

export const api = {
  get: <T>(path: string) => request<T>('GET', path),
  post: <T>(path: string, body?: unknown) => request<T>('POST', path, body),
  put: <T>(path: string, body?: unknown) => request<T>('PUT', path, body),
  patch: <T>(path: string, body?: unknown) => request<T>('PATCH', path, body),
  delete: <T>(path: string) => request<T>('DELETE', path),
};

export const errorMessage = (e: unknown): string => (e instanceof Error ? e.message : '未知错误');
