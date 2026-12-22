import type { Answer, Sent } from '../data-plane/harness.mts';

type Any = any;

/** What an upstream of a vendor may look like. */
export interface VendorCases {
  registration: Any;
  config: () => unknown;
  /** What the upstream keeps between requests. */
  state?: () => unknown;
  /** That state, not as it should be. */
  spoiled?: (state: unknown) => unknown;
  /** The body of a successful answer, or a whole one. */
  answer?: (sent: Sent) => unknown;
  whole?: (sent: Sent) => Answer | undefined;
}

export const ENDPOINTS = ['openaiCompletions', 'openaiChatCompletions', 'openaiResponses', 'anthropicMessages', 'geminiGenerateContent', 'openaiEmbeddings', 'openaiImagesGenerations', 'openaiImagesEdits', 'rerank', 'openaiAudioTranscriptions', 'decision'];
export const RULES = [
  { key: 'x-a', value: null }, { key: ' X-A ', value: ' v\t' }, { key: 'x-b', value: '' }, { key: 'host', value: null }, { key: 'anthropic-version', value: 'x' }, { key: 'anthropic-beta', value: null }, { key: 'a b', value: null }, { key: 'x-c', value: 'a\nb' },
  { key: 'x-c', value: '\u4e2d' }, { key: 'x-c', value: 'caf\u00e9' }, { key: 'content-length', value: '1' }, { key: 'x-d', value: 5 }, { key: 'x-d', value: null, more: 1 }, { key: 'authorization', value: 'Basic x' }, { key: 'upgrade', value: null },
];
