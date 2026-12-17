// Talks to the setup server. Every call carries the token from the page address; the token
// is moved out of the address bar at start so it does not linger in history or screenshots.

const KEY = 'telegram-mcp-setup-token';

function takeToken(): string {
  const fromHash = location.hash.replace(/^#/, '');
  if (fromHash) {
    sessionStorage.setItem(KEY, fromHash);
    history.replaceState(null, '', location.pathname + location.search);
    return fromHash;
  }
  return sessionStorage.getItem(KEY) ?? '';
}

const token = takeToken();

export class ApiError extends Error {
  constructor(
    message: string,
    readonly status: number,
  ) {
    super(message);
  }
}

async function call<T>(method: 'GET' | 'POST', path: string, body?: unknown): Promise<T> {
  let res: Response;
  try {
    res = await fetch(`/api${path}`, {
      method,
      headers: {
        'x-setup-token': token,
        ...(body === undefined ? {} : { 'content-type': 'application/json' }),
      },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
  } catch {
    throw new ApiError('The setup server stopped. Run telegram-mcp-login --web again.', 0);
  }
  const text = await res.text();
  const data: unknown = text ? JSON.parse(text) : null;
  if (!res.ok) {
    const message =
      data && typeof data === 'object' && 'error' in data && typeof data.error === 'string'
        ? data.error
        : `The request failed (${res.status}).`;
    throw new ApiError(message, res.status);
  }
  return data as T;
}

export const get = <T>(path: string) => call<T>('GET', path);
export const post = <T>(path: string, body: unknown = {}) => call<T>('POST', path, body);
export const hasToken = token !== '';

// Shapes of the server's answers.

export interface Account {
  label: string;
  name: string;
  username: string | null;
  phone: string | null;
  id: number;
}

export type Step =
  | { step: 'connecting' }
  | { step: 'qr'; size: number; modules: string; expires: number }
  | { step: 'phone' }
  | { step: 'code'; phone: string; delivery: 'app' | 'sms' | 'call' | 'email' | 'other' }
  | { step: 'password'; hint: string | null }
  | { step: 'done'; account: Account }
  | { step: 'failed'; message: string };

export type AccessMode = 'all' | 'allow' | 'block';

export interface Access {
  mode: AccessMode;
  chats: (number | string)[];
}

export interface State {
  version: string;
  settings_file: string | null;
  secrets: 'keychain' | 'file';
  test_dc: boolean;
  credentials: { api_id: number; from: 'page' | 'saved' | 'app' } | null;
  accounts: { label: string }[];
  access: Access;
  // Folders the assistant may read and save files in, as saved.
  folders: string[];
  // Common folders that exist on this computer.
  folder_suggestions: { name: string; path: string }[];
  login: Step | null;
  server: { path: string; found: boolean };
  // The first read of the saved secrets from the system keychain.
  keychain_read: KeychainRead;
  os: string;
}

export interface KeychainRead {
  state: 'reading' | 'done' | 'failed';
  error: string | null;
}

export interface Chat {
  id: number;
  title: string;
  kind: 'user' | 'bot' | 'group' | 'channel' | 'saved';
  username: string | null;
}

export interface Client {
  id: string;
  name: string;
  detected: boolean;
  connected: boolean;
  // The entry starts telegram-mcp; another program's entry is never removed.
  ours: boolean;
  location: string;
}

export interface CountryCode {
  code: string;
  prefixes: string[];
  patterns: string[];
}

export interface Country {
  iso2: string;
  name: string;
  codes: CountryCode[];
}
