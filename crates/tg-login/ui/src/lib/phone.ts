// Phone numbers as the Telegram apps show them: the country found from the calling code and
// the digits grouped by that country's pattern ("XX XXX XX XX").

import type { Country, CountryCode } from './api';

export interface Match {
  country: Country;
  code: CountryCode;
}

/** The country whose calling code (and number prefix) best matches `digits`. */
export function findCountry(countries: Country[], digits: string): Match | undefined {
  let best: Match | undefined;
  let bestLen = -1;
  for (const country of countries) {
    for (const code of country.codes) {
      if (!digits.startsWith(code.code)) continue;
      const rest = digits.slice(code.code.length);
      const prefixes = code.prefixes.length ? code.prefixes : [''];
      for (const prefix of prefixes) {
        if (!rest.startsWith(prefix) && !prefix.startsWith(rest)) continue;
        const len = code.code.length + Math.min(prefix.length, rest.length);
        if (len > bestLen) {
          best = { country, code };
          bestLen = len;
        }
      }
    }
  }
  return best;
}

/** `digits` (calling code included) as `+998 90 123 45 67`. */
export function formatPhone(digits: string, match: Match | undefined): string {
  if (!digits) return '';
  if (!match) return `+${digits}`;
  const code = match.code.code;
  const rest = digits.slice(code.length);
  const pattern =
    match.code.patterns.find((p) => p.replace(/ /g, '').length >= rest.length) ??
    match.code.patterns[0];
  if (!rest) return `+${code}`;
  if (!pattern) return `+${code} ${rest}`;
  let out = '';
  let i = 0;
  for (const ch of pattern) {
    if (i >= rest.length) break;
    if (ch === 'X' || /\d/.test(ch)) {
      out += rest[i];
      i += 1;
    } else {
      out += ch;
    }
  }
  if (i < rest.length) out += rest.slice(i);
  return `+${code} ${out.trimEnd()}`;
}

/** The pattern placeholder after what was typed, for the faint hint in the field. */
export function placeholderAfter(digits: string, match: Match | undefined): string {
  if (!match) return '';
  const rest = digits.slice(match.code.code.length);
  const pattern = match.code.patterns[0];
  if (!pattern) return '';
  let count = 0;
  for (let i = 0; i < pattern.length; i += 1) {
    if (count === rest.length) return pattern.slice(i).replace(/X/g, '‒');
    if (pattern[i] === 'X') count += 1;
  }
  return '';
}

/** A flag drawn from the two regional letters of `iso2`. */
export function flag(iso2: string): string {
  if (!/^[A-Za-z]{2}$/.test(iso2)) return '';
  return String.fromCodePoint(...[...iso2.toUpperCase()].map((c) => 0x1f1a5 + c.charCodeAt(0)));
}
