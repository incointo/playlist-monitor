const CONTROL_CHAR_RE = /[\u0000-\u001f\u007f]/;
const WHITESPACE_OR_CONTROL_RE = /[\s\u0000-\u001f\u007f]/;
const MAX_COOKIES = 512;

export function isYoutubeDomain(domain) {
  if (typeof domain !== 'string') return false;
  const normalized = domain.trim().replace(/^\.+/, '').toLowerCase();
  if (!normalized || normalized.length > 253) return false;
  return normalized === 'youtube.com' || normalized.endsWith('.youtube.com');
}

function validPath(path) {
  return typeof path === 'string' && path.startsWith('/') && !CONTROL_CHAR_RE.test(path);
}

function validDomain(domain, hostOnly) {
  if (typeof domain !== 'string' || !domain) return false;
  if (hostOnly && domain.startsWith('.')) return false;
  const host = domain.startsWith('.') ? domain.slice(1) : domain;
  if (!host || host.length > 253) return false;
  return host.split('.').every((label) => (
    label.length > 0
      && label.length <= 63
      && !label.startsWith('-')
      && !label.endsWith('-')
      && /^[A-Za-z0-9-]+$/.test(label)
  ));
}

export function filterYoutubeCookies(rawCookies, nowSec = Math.floor(Date.now() / 1000)) {
  if (!Array.isArray(rawCookies)) return [];
  const results = [];
  const seen = new Set();

  for (const cookie of rawCookies) {
    if (!cookie || typeof cookie !== 'object') continue;
    if (cookie.partitionKey != null) continue;
    if (!isYoutubeDomain(cookie.domain)) continue;

    const rawHostOnly = Boolean(cookie.hostOnly);
    const domainText = cookie.domain.trim().toLowerCase();
    const domain = rawHostOnly
      ? domainText.replace(/^\.+/, '')
      : (domainText.startsWith('.') ? domainText : `.${domainText}`);
    if (!validDomain(domain, rawHostOnly)) continue;

    const path = typeof cookie.path === 'string' && cookie.path ? cookie.path : '/';
    if (!validPath(path)) continue;

    const name = typeof cookie.name === 'string' ? cookie.name : '';
    const value = typeof cookie.value === 'string' ? cookie.value : '';
    if ((!name && !value) || WHITESPACE_OR_CONTROL_RE.test(name) || CONTROL_CHAR_RE.test(value)) continue;

    const session = Boolean(cookie.session) || cookie.expirationDate == null;
    let expirationDate = null;
    if (!session) {
      const exp = Number(cookie.expirationDate);
      if (!Number.isFinite(exp) || exp <= nowSec) continue;
      expirationDate = Math.floor(exp);
    }

    const key = `${domain}\t${path}\t${name}`;
    if (seen.has(key)) continue;
    seen.add(key);

    results.push({
      domain,
      hostOnly: rawHostOnly,
      path,
      secure: Boolean(cookie.secure),
      httpOnly: Boolean(cookie.httpOnly),
      session,
      expirationDate,
      name,
      value,
    });
    if (results.length >= MAX_COOKIES) break;
  }

  return results;
}
