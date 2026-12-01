import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import type {
  BaseCodingAgent,
  ExecutorConfig,
  ExecutorProfile,
  ExecutorProfileId,
  ModelSelectorConfig,
} from 'shared/types';
import {
  getInitialExecutorConfig,
  getVariantOptions,
} from '@/shared/lib/executor';
import { withRecentReasoning } from '@/shared/lib/recentModels';
import { usePresetOptions } from '@/shared/hooks/usePresetOptions';
import { useModelSelectorConfig } from '@/shared/hooks/useExecutorDiscovery';
import { useHostId } from '@/shared/providers/HostIdProvider';

function getProfileKey(
  executor: BaseCodingAgent | null,
  variant: string | null
): string | null {
  if (!executor) return null;
  return `${executor}:${variant ?? 'DEFAULT'}`;
}

const OVERRIDE_FIELDS = [
  'agent_id',
  'reasoning_id',
  'permission_policy',
] as const;

/**
 * Resolves effective executor.
 * userSelections.executor → scratch → lastUsedConfig → configDefault → first available
 */
function useEffectiveExecutor(
  userSelections: Partial<ExecutorConfig>,
  profiles: Record<string, ExecutorProfile> | null,
  scratchConfig: ExecutorConfig | null | undefined,
  lastUsedConfig: ExecutorConfig | null,
  configExecutorProfile: ExecutorProfileId | null | undefined,
  disabledExecutors: BaseCodingAgent[] | undefined
) {
  const options = useMemo(
    () => Object.keys(profiles ?? {}) as BaseCodingAgent[],
    [profiles]
  );

  // First enabled agent, used as the last-resort fallback so a hidden agent is
  // never auto-selected. Falls back to the full list if every agent is hidden.
  const fallback = useMemo(() => {
    const disabled = new Set(disabledExecutors ?? []);
    const enabled = options.filter((e) => !disabled.has(e));
    return (enabled.length > 0 ? enabled : options)[0] ?? null;
  }, [options, disabledExecutors]);

  const effective = useMemo(
    () =>
      userSelections.executor ??
      scratchConfig?.executor ??
      lastUsedConfig?.executor ??
      configExecutorProfile?.executor ??
      fallback,
    [
      userSelections.executor,
      scratchConfig,
      lastUsedConfig,
      configExecutorProfile,
      fallback,
    ]
  );

  return { effective, options };
}

/**
 * Resolves effective variant.
 * userSelections.variant → scratch (if same executor) → lastUsedConfig (if same executor)
 * → configDefault → DEFAULT/first
 */
function useEffectiveVariant(
  userSelections: Partial<ExecutorConfig>,
  effectiveExecutor: BaseCodingAgent | null,
  profiles: Record<string, ExecutorProfile> | null,
  scratchConfig: ExecutorConfig | null | undefined,
  lastUsedConfig: ExecutorConfig | null,
  configExecutorProfile: ExecutorProfileId | null | undefined
) {
  const options = useMemo(
    () => getVariantOptions(effectiveExecutor, profiles),
    [effectiveExecutor, profiles]
  );

  const wasUserSelected = 'variant' in userSelections;

  const resolved = useMemo(() => {
    if (wasUserSelected) return userSelections.variant ?? null;

    if (
      scratchConfig !== undefined &&
      scratchConfig?.executor === effectiveExecutor &&
      scratchConfig?.variant !== undefined
    ) {
      return scratchConfig.variant ?? null;
    }

    if (lastUsedConfig?.executor === effectiveExecutor) {
      return lastUsedConfig.variant ?? null;
    }

    if (configExecutorProfile?.executor === effectiveExecutor) {
      return configExecutorProfile.variant ?? null;
    }

    return (options.includes('DEFAULT') ? 'DEFAULT' : options[0]) ?? null;
  }, [
    wasUserSelected,
    userSelections.variant,
    scratchConfig,
    effectiveExecutor,
    lastUsedConfig,
    configExecutorProfile,
    options,
  ]);

  return { resolved, options, wasUserSelected };
}

/**
 * Resolves each override field independently through the fallback chain:
 * userSelections[field] → scratch[field] → lastUsed[field] → preset[field]
 */
function useEffectiveOverrides(
  effectiveExecutor: BaseCodingAgent | null,
  resolvedVariant: string | null,
  userSelections: Partial<ExecutorConfig>,
  scratchConfig: ExecutorConfig | null | undefined,
  lastUsedConfig: ExecutorConfig | null,
  presetOptions: ExecutorConfig | null | undefined
) {
  return useMemo((): ExecutorConfig | null => {
    if (!effectiveExecutor) return null;

    const profileKey = getProfileKey(effectiveExecutor, resolvedVariant);
    const scratchMatches = scratchConfig
      ? getProfileKey(scratchConfig.executor, scratchConfig.variant ?? null) ===
        profileKey
      : false;
    const lastUsedMatches = lastUsedConfig
      ? getProfileKey(
          lastUsedConfig.executor,
          lastUsedConfig.variant ?? null
        ) === profileKey
      : false;

    const resolved: ExecutorConfig = {
      executor: effectiveExecutor,
      variant: resolvedVariant,
    };

    const sources = [
      userSelections,
      scratchMatches ? scratchConfig : null,
      lastUsedMatches ? lastUsedConfig : null,
      presetOptions,
    ];
    const modelSource = sources.find(
      (source) => source?.model_id !== undefined
    );
    if (modelSource) {
      // Clearing a session model restores the profile's model, including legacy presets.
      resolved.model_id =
        modelSource.model_id ?? presetOptions?.model_id ?? null;
    }

    for (const field of OVERRIDE_FIELDS) {
      const modelMustMatch = field === 'reasoning_id';
      const scratchModelMatches =
        !modelMustMatch || scratchConfig?.model_id === resolved.model_id;
      const lastUsedModelMatches =
        !modelMustMatch || lastUsedConfig?.model_id === resolved.model_id;

      const value =
        field in userSelections
          ? userSelections[field]
          : ((scratchMatches && scratchModelMatches
              ? scratchConfig?.[field]
              : undefined) ??
            (lastUsedMatches && lastUsedModelMatches
              ? lastUsedConfig?.[field]
              : undefined) ??
            presetOptions?.[field]);
      if (value !== undefined) {
        (resolved as Record<string, unknown>)[field] = value;
      }
    }

    // A tier belongs to the winning model selection, including explicit Standard
    // (null) and an explicit model with no tier (inherit the host setting).
    const tierSource = sources.find(
      (source) =>
        source?.model_id !== undefined || source?.service_tier !== undefined
    );
    const tier =
      tierSource?.model_id === null && tierSource.service_tier === undefined
        ? presetOptions?.service_tier
        : tierSource?.service_tier;
    if (tier !== undefined) resolved.service_tier = tier;

    return resolved;
  }, [
    effectiveExecutor,
    resolvedVariant,
    userSelections,
    scratchConfig,
    lastUsedConfig,
    presetOptions,
  ]);
}

interface UseExecutorConfigOptions {
  profiles: Record<string, ExecutorProfile> | null;
  lastUsedConfig: ExecutorConfig | null;
  scratchConfig?: ExecutorConfig | null;
  configExecutorProfile?: ExecutorProfileId | null;
  /** Agents the user has hidden from selection. */
  disabledExecutors?: BaseCodingAgent[];
  workspaceId?: string;
  sessionId?: string;
  /** Route model discovery to this host (remote runtime, host-picker flows). */
  hostId?: string | null;
  /**
   * What the selections belong to when that is not a session (a dialog's
   * workspace + host). A new scope starts without the previous one's picks.
   */
  scopeKey?: string;
  onPersist?: (config: ExecutorConfig) => void;
}

interface UseExecutorConfigResult {
  executorConfig: ExecutorConfig | null;
  modelSelectorConfig: ModelSelectorConfig | null | undefined;
  effectiveExecutor: BaseCodingAgent | null;
  selectedVariant: string | null;
  executorOptions: BaseCodingAgent[];
  variantOptions: string[];
  presetOptions: ExecutorConfig | null | undefined;
  setExecutor: (executor: BaseCodingAgent) => void;
  setVariant: (variant: string | null) => void;
  setOverrides: (partial: Partial<ExecutorConfig>) => void;
}

/** Unified executor + variant + model selector overrides management. */
export function useExecutorConfig({
  profiles,
  lastUsedConfig,
  scratchConfig,
  configExecutorProfile,
  disabledExecutors,
  workspaceId,
  sessionId,
  hostId,
  scopeKey,
  onPersist,
}: UseExecutorConfigOptions): UseExecutorConfigResult {
  const contextHostId = useHostId();
  const targetHostId = hostId === undefined ? contextHostId : hostId;
  const [userSelections, setUserSelections] = useState<Partial<ExecutorConfig>>(
    {}
  );

  // Executor choices are scoped to a session. Without resetting here, a
  // handoff target selected in one session can override the active executor
  // when the same chat container navigates to another session.
  useEffect(() => {
    setUserSelections({});
  }, [sessionId, scopeKey]);

  const executor = useEffectiveExecutor(
    userSelections,
    profiles,
    scratchConfig,
    lastUsedConfig,
    configExecutorProfile,
    disabledExecutors
  );

  // Hide disabled agents from selection, but keep the effective one visible so
  // the current selection never disappears.
  const executorOptions = useMemo(() => {
    const disabled = new Set(disabledExecutors ?? []);
    return executor.options.filter(
      (e) => !disabled.has(e) || e === executor.effective
    );
  }, [executor.options, executor.effective, disabledExecutors]);

  const variant = useEffectiveVariant(
    userSelections,
    executor.effective,
    profiles,
    scratchConfig,
    lastUsedConfig,
    configExecutorProfile
  );

  const { data: presetOptions } = usePresetOptions(
    executor.effective,
    variant.resolved,
    targetHostId
  );
  const { config: modelSelectorConfig } = useModelSelectorConfig(
    executor.effective,
    {
      variant: variant.resolved,
      workspaceId: sessionId ? workspaceId : undefined,
      sessionId,
      hostId: targetHostId,
    }
  );

  const resolvedExecutorConfig = useEffectiveOverrides(
    executor.effective,
    variant.resolved,
    userSelections,
    scratchConfig,
    lastUsedConfig,
    presetOptions
  );
  const executorConfig = useMemo(
    () =>
      withRecentReasoning(
        resolvedExecutorConfig,
        profiles,
        modelSelectorConfig
      ),
    [resolvedExecutorConfig, profiles, modelSelectorConfig]
  );

  const profileKey = getProfileKey(executor.effective, variant.resolved);
  const prevProfileKeyRef = useRef<string | null>(profileKey);
  useEffect(() => {
    const prev = prevProfileKeyRef.current;
    prevProfileKeyRef.current = profileKey;
    if (prev !== null && prev !== profileKey) {
      setUserSelections((s) => {
        const { executor, variant, ...rest } = s;
        if (Object.keys(rest).length === 0) return s;
        return { executor, variant };
      });
    }
  }, [profileKey]);

  const onPersistRef = useRef(onPersist);
  onPersistRef.current = onPersist;

  const persist = useCallback((config: ExecutorConfig | null) => {
    if (config) onPersistRef.current?.(config);
  }, []);

  // Setting executor → replaces entire selections with just { executor }.
  // Clears variant + all override fields.
  const setExecutor = useCallback(
    (exec: BaseCodingAgent) => {
      setUserSelections({ executor: exec });
      // Persist with auto-resolved variant (no overrides)
      persist(getInitialExecutorConfig(exec, profiles));
    },
    [profiles, persist]
  );

  // Setting variant → keeps executor, sets variant, clears all override fields.
  // Since 'variant' is in userSelections → variantWasUserSelected=true
  // → override fields fall through to preset options for the new variant.
  const setVariant = useCallback(
    (v: string | null) => {
      setUserSelections((prev) => ({ executor: prev.executor, variant: v }));
      if (executor.effective) {
        persist({ executor: executor.effective, variant: v });
      }
    },
    [executor.effective, persist]
  );

  // Model selector updates individual override fields (merge into existing).
  // Reasoning and service tier belong to the selected model.
  const setOverrides = useCallback(
    (partial: Partial<ExecutorConfig>) => {
      setUserSelections((prev) => {
        const next = { ...prev, ...partial };
        if ('model_id' in partial && !('service_tier' in partial)) {
          delete next.service_tier;
        }
        if ('model_id' in partial && !('reasoning_id' in partial)) {
          delete next.reasoning_id;
        }
        if (executor.effective) {
          const saved = {
            ...resolvedExecutorConfig,
            ...next,
            executor: executor.effective,
            variant: variant.resolved,
          };
          if ('model_id' in next) {
            // The draft must carry the winning model even when its tier is inherited.
            // Avoid copying the previous model's settings onto a new selection.
            if (!('service_tier' in next)) delete saved.service_tier;
            if (!('reasoning_id' in next)) delete saved.reasoning_id;
          }
          persist(saved);
        }
        return next;
      });
    },
    [executor.effective, variant.resolved, persist, resolvedExecutorConfig]
  );

  return {
    executorConfig,
    modelSelectorConfig,
    effectiveExecutor: executor.effective,
    selectedVariant: variant.resolved,
    executorOptions,
    variantOptions: variant.options,
    presetOptions,
    setExecutor,
    setVariant,
    setOverrides,
  };
}
