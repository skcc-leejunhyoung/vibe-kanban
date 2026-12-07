import {
  BaseCodingAgent,
  PermissionPolicy,
  type ExecutorConfig,
  type ModelSelectorConfig,
} from 'shared/types';
import {
  getSelectedModel,
  legacyFastSelection,
  modelServiceTiers,
  usesLegacyFastCatalog,
  parseModelId,
} from './modelSelector';

/** Keep uploaded files in the draft while applying a standalone setting. */
export function splitComposerSettingsPrompt(prompt: string) {
  const attachments: string[] = [];
  const commandPrompt = prompt.replace(
    /^!?\[(?:\\.|[^\]\\\r\n])*\]\(\.vibe-attachments\/[^\r\n)]+\)[ \t]*\r?$/gm,
    (attachment) => {
      attachments.push(attachment.trim());
      return '';
    }
  );
  return {
    commandPrompt: commandPrompt.trim(),
    remainingMessage: attachments.join('\n\n'),
  };
}

/** Session settings belong to Vibe; changing the CLI's global config loses to its overrides. */
export function composerSlashCommandOverrides(
  prompt: string,
  config: ExecutorConfig,
  models?: ModelSelectorConfig | null,
  hostTier?: string | null
): Partial<ExecutorConfig> | null {
  if (
    config.executor !== BaseCodingAgent.CODEX &&
    config.executor !== BaseCodingAgent.CLAUDE_CODE &&
    config.executor !== BaseCodingAgent.ANTIGRAVITY
  ) {
    return null;
  }
  const match =
    /^\/(models?|reasoning|effort|config|settings|plan|permissions|approvals|fast)(?:\s+([^\n]*))?$/i.exec(
      prompt.trim()
    );
  if (!match) return null;
  const command = match[1].toLowerCase();
  const argument = (match[2] ?? '').trim();
  // Antigravity runs its own /plan from the prompt.
  if (command === 'plan' && config.executor === BaseCodingAgent.ANTIGRAVITY) {
    return null;
  }
  if (command === 'config' || command === 'settings') {
    if (!argument || argument === '--help') return null;
    const overrides: Partial<ExecutorConfig> = {};
    let reasoningSet = false;
    for (const setting of argument.split(/\s+/)) {
      const [key, ...parts] = setting.split('=');
      const value = parts.join('=');
      const mapped =
        key === 'model'
          ? 'model'
          : ['effort', 'effortLevel', 'reasoning'].includes(key)
            ? 'reasoning'
            : null;
      if (!mapped || !value)
        throw new Error(
          'Usage: /config model=<id> effort=<level>; use Vibe Settings for other preferences.'
        );
      const partial = composerSlashCommandOverrides(
        `/${mapped} ${value}`,
        config,
        models
      );
      if (!partial) throw new Error('Usage: /config model=<id> effort=<level>');
      if (mapped === 'model' && reasoningSet) delete partial.reasoning_id;
      if (mapped === 'reasoning') reasoningSet = true;
      Object.assign(overrides, partial);
    }
    return overrides;
  }
  if (command === 'fast') {
    if (config.executor !== BaseCodingAgent.CODEX || argument === 'status') {
      return null;
    }
    if (!['', 'on', 'off', 'ultrafast'].includes(argument)) {
      throw new Error('Usage: /fast [on|off|ultrafast|status]');
    }
    if (!models)
      throw new Error(
        'Wait for the model list before changing the service tier.'
      );
    const { modelId, fast } = legacyFastSelection(
      config.model_id ?? models.default_model,
      models
    );
    const parsed = parseModelId(modelId, models.providers.length > 0);
    const model = getSelectedModel(
      models.models,
      parsed.providerId,
      parsed.modelId
    );
    const legacy = usesLegacyFastCatalog(model);
    const tiers = modelServiceTiers(model);
    const current =
      config.service_tier === undefined && fast
        ? 'priority'
        : config.service_tier === undefined
          ? legacy
            ? null
            : hostTier
          : config.service_tier;
    if (!argument && current === undefined) {
      throw new Error('The execution host service tier is unavailable.');
    }
    const currentId = current === 'fast' ? 'priority' : current;
    const accelerated =
      (currentId === 'priority' || currentId === 'ultrafast') &&
      tiers.some((option) => option.id === currentId);
    const tier =
      argument === 'off' || (!argument && accelerated)
        ? null
        : argument === 'ultrafast'
          ? 'ultrafast'
          : 'priority';
    if (!model || (tier && !tiers.some((option) => option.id === tier))) {
      throw new Error(
        'Select a model that supports the requested service tier first.'
      );
    }
    return {
      model_id: legacy && tier === 'priority' ? `${modelId}-fast` : modelId,
      service_tier: legacy ? undefined : tier,
      reasoning_id: config.reasoning_id ?? null,
    };
  }
  if (command === 'plan') {
    if (!['', 'on', 'off'].includes(argument)) return null;
    const enabled =
      argument === 'on' ||
      (!argument && config.permission_policy !== PermissionPolicy.PLAN);
    return {
      permission_policy: enabled
        ? PermissionPolicy.PLAN
        : PermissionPolicy.SUPERVISED,
    };
  }
  if (!argument) return null;
  if (command === 'model' || command === 'models') {
    if (command === 'models' && config.executor !== BaseCodingAgent.CODEX)
      return null;
    if (/\s/.test(argument)) throw new Error('Usage: /model <model-id>');
    if (config.executor === BaseCodingAgent.CODEX) {
      const { modelId, fast } = legacyFastSelection(argument, models);
      const parsed = parseModelId(modelId, !!models?.providers.length);
      if (
        models &&
        usesLegacyFastCatalog(
          getSelectedModel(models.models, parsed.providerId, parsed.modelId)
        )
      ) {
        return {
          model_id: argument,
          service_tier: undefined,
          reasoning_id: null,
        };
      }
      const selected = legacyFastSelection(
        config.model_id ?? models?.default_model,
        models
      );
      // A bare OpenAI id and the picker’s openai/<id> refer to the same model.
      if (
        modelId?.replace(/^openai\//i, '').toLowerCase() ===
        selected.modelId?.replace(/^openai\//i, '').toLowerCase()
      ) {
        if (!fast && config.model_id) return {};
        return {
          model_id: modelId,
          service_tier: fast ? 'priority' : config.service_tier,
          reasoning_id: config.reasoning_id ?? null,
        };
      }
      return {
        model_id: modelId,
        service_tier: fast ? 'priority' : undefined,
        reasoning_id: null,
      };
    }
    return { model_id: argument, reasoning_id: null };
  }
  if (command === 'reasoning' || command === 'effort') {
    if (
      argument === 'status' &&
      config.executor === BaseCodingAgent.CLAUDE_CODE
    )
      return null;
    if (config.executor === BaseCodingAgent.ANTIGRAVITY) {
      // Antigravity's levels differ by model; some models have none.
      if (!models)
        throw new Error('Wait for the model list before changing the effort.');
      const parsed = parseModelId(
        config.model_id ?? models.default_model,
        models.providers.length > 0
      );
      const levels =
        getSelectedModel(
          models.models,
          parsed.providerId,
          parsed.modelId
        )?.reasoning_options.map((option) => option.id) ?? [];
      if (!levels.length)
        throw new Error('The selected model has no effort levels.');
      if (!levels.includes(argument))
        throw new Error(`Usage: /${command} ${levels.join('|')}`);
      return { reasoning_id: argument };
    }
    const levels =
      config.executor === BaseCodingAgent.CODEX
        ? ['none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max', 'ultra']
        : ['auto', 'low', 'medium', 'high', 'xhigh', 'max', 'ultracode'];
    if (!levels.includes(argument)) {
      throw new Error(`Usage: /${command} ${levels.join('|')}`);
    }
    return { reasoning_id: argument };
  }
  switch (argument) {
    case 'auto':
      return { permission_policy: PermissionPolicy.AUTO };
    case 'supervised':
      return { permission_policy: PermissionPolicy.SUPERVISED };
    case 'plan':
      return { permission_policy: PermissionPolicy.PLAN };
    case 'dont_ask':
      return { permission_policy: PermissionPolicy.DONT_ASK };
    default:
      throw new Error('Usage: /permissions auto|supervised|plan|dont_ask');
  }
}

export function composerSessionCommand(
  prompt: string,
  executor: BaseCodingAgent
) {
  if (![BaseCodingAgent.CODEX, BaseCodingAgent.CLAUDE_CODE].includes(executor))
    return null;
  const match =
    /^\/(rename|ps|warnings|config|settings)(?:[ \t]+([^\r\n]*))?$/i.exec(
      prompt.trim()
    );
  if (!match) return null;
  const command = match[1].toLowerCase();
  const argument = (match[2] ?? '').trim();
  if (command === 'config' || command === 'settings') {
    if (argument === '--help') return { command: 'config-help', argument: '' };
    return argument ? null : { command: 'settings', argument: '' };
  }
  if (command !== 'rename' && argument) throw new Error(`Usage: /${command}`);
  return { command, argument };
}
