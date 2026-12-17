import { get } from './api';

export interface Update {
  version: string;
  url: string | null;
  command: string;
}

// Asked once per page load; a failure means no notice.
let asked: Promise<Update | null> | null = null;

export function newerVersion(): Promise<Update | null> {
  asked ??= get<{ update: Update | null }>('/update')
    .then((r) => r.update)
    .catch(() => null);
  return asked;
}
