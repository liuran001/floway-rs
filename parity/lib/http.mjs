// Client side of a scenario step: send the request, capture the response in a
// comparable form (status, semantic headers, parsed body).

// Framing and per-connection headers say nothing about gateway behavior.
const TRANSPORT_HEADERS = new Set(['connection', 'keep-alive', 'transfer-encoding', 'content-length', 'date', 'server']);

export const parseSse = text => {
  const events = [];
  for (const block of text.split(/\r?\n\r?\n/)) {
    if (block.trim() === '') continue;
    const event = {};
    const data = [];
    for (const line of block.split(/\r?\n/)) {
      if (line.startsWith(':')) { event.comment = (event.comment ?? '') + line.slice(1).trim(); continue; }
      const colon = line.indexOf(':');
      const field = colon === -1 ? line : line.slice(0, colon);
      const value = colon === -1 ? '' : line.slice(colon + 1).replace(/^ /, '');
      if (field === 'data') data.push(value);
      else event[field] = value;
    }
    if (data.length > 0) {
      const joined = data.join('\n');
      try { event.data = JSON.parse(joined); } catch { event.data = joined; }
    }
    events.push(event);
  }
  return events;
};

export const parseBody = (contentType, text) => {
  const type = (contentType ?? '').toLowerCase();
  if (type.includes('text/event-stream')) return { sse: parseSse(text) };
  if (type.includes('json')) {
    try { return { json: JSON.parse(text) }; } catch { return { text }; }
  }
  return text === '' ? {} : { text };
};

export const semanticHeaders = headers => Object.fromEntries(
  [...headers.entries()]
    .map(([k, v]) => [k.toLowerCase(), v])
    .filter(([k]) => !TRANSPORT_HEADERS.has(k))
    .sort(([a], [b]) => a.localeCompare(b)),
);

export const sendStep = async (baseUrl, step) => {
  const headers = { ...step.headers };
  let body = step.body;
  if (body !== undefined && typeof body !== 'string') {
    body = JSON.stringify(body);
    headers['content-type'] ??= 'application/json';
  }
  const response = await fetch(`${baseUrl}${step.path}`, {
    method: step.method ?? (body === undefined ? 'GET' : 'POST'),
    headers,
    body,
    redirect: 'manual',
  });
  const text = await response.text();
  return {
    status: response.status,
    headers: semanticHeaders(response.headers),
    ...parseBody(response.headers.get('content-type'), text),
  };
};
