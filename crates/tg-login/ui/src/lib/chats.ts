import type { Chat } from './api';

/** The second line of a chat row: its kind and @username. */
export function kindText(chat: Chat): string {
  const kind = {
    user: 'person',
    bot: 'bot',
    group: 'group',
    channel: 'channel',
    saved: 'your own cloud chat',
  }[chat.kind];
  return chat.username ? `@${chat.username}, ${kind}` : kind;
}
