// Where the TypeScript is not followed on purpose (docs/compat-contract.md):
// its sources as they would be without that part, to compare the rest with.

/** The replacements in a source, by the end of its path. Each has to be found. */
const DEPARTURES = {
  // Requests are not made to look like ones of Claude Code: what a client asks
  // is sent on as it is, and Floway's own requests do not name another program.
  '/upstreams/claude-code/runtime/src/headers.ts': [
    [/\.\.\.BASE_HEADERS,\s*'anthropic-beta': ANTHROPIC_BETA_SONNET_OPUS/, `accept: 'application/json', 'anthropic-version': '2023-06-01', 'anthropic-beta': 'oauth-2025-04-20'`],
  ],
  '/upstreams/claude-code/runtime/src/pipelines/stages/build-http-request.ts': [
    [/isClaudeCodeShapedRequest\(\{[^}]*\}\)/, 'true'],
    [`const headers = req['outbound.http.headers'] ?? [];`, `
      let headers = req['outbound.http.headers'] ?? [];
      const beta = new Headers(headersToPlainEntries(headers)).get('anthropic-beta')?.split(',') ?? [];
      if (!beta.includes('oauth-2025-04-20')) headers = setHeader(headers, 'anthropic-beta', [...beta, 'oauth-2025-04-20'].join(','));
      if (!hasHeader(headers, 'anthropic-version')) headers = setHeader(headers, 'anthropic-version', '2023-06-01');`],
  ],
  '/upstreams/claude-code/runtime/src/usage-probe.ts': [[`'user-agent': CLAUDE_CODE_OAUTH_USER_AGENT,`, '']],
  '/upstreams/claude-code/runtime/src/auth/oauth.ts': [[`'user-agent': CLAUDE_CODE_OAUTH_USER_AGENT,`, '']],
};

export const departed = (path, source) => {
  const at = path.replaceAll('\\', '/');
  const replacements = Object.entries(DEPARTURES).find(([end]) => at.endsWith(end))?.[1] ?? [];
  return replacements.reduce((text, [what, by]) => {
    const made = text.replace(what, () => by);
    if (made === text) throw new Error(`${path} has no ${what} to depart from`);
    return made;
  }, source);
};
