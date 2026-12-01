import { describe, expect, it } from 'vitest';
import type { ModelSelectorConfig } from 'shared/types';
import { legacyFastSelection } from './modelSelector';

describe('legacyFastSelection', () => {
  const catalog: ModelSelectorConfig = {
    providers: [
      { id: 'openai', name: 'OpenAI' },
      { id: 'custom', name: 'Custom' },
    ],
    default_model: null,
    agents: [],
    permissions: [],
    models: ['openai', 'custom'].map((provider_id) => ({
      id: 'test-model',
      name: 'Test',
      provider_id,
      reasoning_options: [],
      service_tiers:
        provider_id === 'openai' ? [{ id: 'priority', name: 'Fast' }] : [],
    })),
  };

  it.each([
    ['test-model-fast', 'test-model', true],
    ['openai/test-model-fast', 'openai/test-model', true],
    ['custom/test-model-fast', 'custom/test-model-fast', false],
    ['unknown-fast', 'unknown-fast', false],
    ['test-model', 'test-model', false],
    [null, null, false],
  ] as const)('resolves %s within its provider', (stored, modelId, fast) => {
    expect(legacyFastSelection(stored, catalog)).toEqual({ modelId, fast });
  });
});
