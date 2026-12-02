import type {
  ModelInfo,
  ModelSelectorConfig,
  ModelServiceTier,
  ReasoningOption,
} from 'shared/types';

function toPrettyCase(value: string): string {
  return value
    .split('_')
    .map((word) => word.charAt(0).toUpperCase() + word.slice(1).toLowerCase())
    .join(' ');
}

export function getSelectedModel(
  models: ModelInfo[],
  selectedProviderId: string | null,
  selectedModelId: string | null
): ModelInfo | null {
  if (!selectedModelId) return null;
  const selectedId = selectedModelId.toLowerCase();
  if (selectedProviderId) {
    const providerId = selectedProviderId.toLowerCase();
    return (
      models.find(
        (model) =>
          model.id.toLowerCase() === selectedId &&
          model.provider_id?.toLowerCase() === providerId
      ) ?? null
    );
  }
  return models.find((model) => model.id.toLowerCase() === selectedId) ?? null;
}

export function getReasoningLabel(
  options: ReasoningOption[],
  selectedId: string | null
): string | null {
  if (!selectedId) return null;
  return (
    options.find((option) => option.id === selectedId)?.label ??
    toPrettyCase(selectedId)
  );
}

export function parseModelId(
  value?: string | null,
  hasProviders?: boolean
): {
  providerId: string | null;
  modelId: string | null;
} {
  if (!value) return { providerId: null, modelId: null };
  if (!hasProviders) return { providerId: null, modelId: value };
  const slashIdx = value.indexOf('/');
  if (slashIdx === -1) return { providerId: null, modelId: value };
  return {
    providerId: value.substring(0, slashIdx),
    modelId: value.substring(slashIdx + 1),
  };
}

export function resolveDefaultModelId(
  models: ModelInfo[],
  providerId: string | null,
  defaultModel: string | null | undefined,
  hasProviders?: boolean
): string | null {
  if (models.length === 0) return null;
  const scoped = providerId
    ? models.filter((model) => model.provider_id === providerId)
    : models;
  if (scoped.length === 0) return null;

  const { providerId: defaultProvider, modelId: defaultId } = parseModelId(
    defaultModel,
    hasProviders
  );
  if (
    defaultId &&
    (!providerId || !defaultProvider || providerId === defaultProvider)
  ) {
    const match = scoped.find((model) => model.id === defaultId);
    if (match) return match.id;
  }

  if (!defaultModel) return null;

  return scoped[0]?.id ?? null;
}

export function isModelAvailable(
  config: ModelSelectorConfig,
  providerId: string,
  modelId: string
): boolean {
  const providerLower = providerId.toLowerCase();
  const modelLower = modelId.toLowerCase();
  return config.models.some(
    (model) =>
      model.id.toLowerCase() === modelLower &&
      model.provider_id?.toLowerCase() === providerLower
  );
}

export function resolveDefaultReasoningId(
  options: ReasoningOption[]
): string | null {
  return (
    options.find((option) => option.is_default)?.id ?? options[0]?.id ?? null
  );
}

export function usesLegacyFastCatalog(model: ModelInfo | null): boolean {
  return (
    model != null &&
    model.service_tiers === undefined &&
    'supports_fast' in model
  );
}

export function modelServiceTiers(model: ModelInfo | null): ModelServiceTier[] {
  if (model?.service_tiers) return model.service_tiers;
  return model && 'supports_fast' in model && model.supports_fast === true
    ? [{ id: 'priority', name: 'Fast' }]
    : [];
}

/** Decode older Codex selections, including provider-scoped presets. */
export function legacyFastSelection(
  value: string | null | undefined,
  config: ModelSelectorConfig | null | undefined
) {
  const { providerId, modelId } = parseModelId(
    value,
    !!config?.providers.length
  );
  const base = modelId?.replace(/-fast$/i, '');
  if (
    config &&
    base &&
    base !== modelId &&
    modelServiceTiers(getSelectedModel(config.models, providerId, base)).some(
      (tier) => tier.id === 'priority'
    )
  ) {
    return { modelId: providerId ? `${providerId}/${base}` : base, fast: true };
  }
  return { modelId: value ?? null, fast: false };
}
