import { createHash, randomUUID } from "node:crypto";

const MAX_BYTES = 1024 * 1024; // published dashboard data (1 MB)
const own = (object, key) => Object.hasOwn(object, key);
const hash = (value) =>
  createHash("sha256").update(JSON.stringify(value)).digest("hex");
const fail = (message, statusCode = 400) => {
  throw Object.assign(new Error(message), { statusCode });
};
const name = (value) =>
  typeof value === "string" &&
  /^[a-zA-Z0-9_-]{1,80}$/.test(value) &&
  !["__proto__", "constructor", "prototype"].includes(value);
const uuid = (value) =>
  typeof value === "string" &&
  /^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(value);
const lifecycleKey = (kind, host, id) =>
  `${kind}:${JSON.stringify([host, id])}`;
const scopeKeys = ["owner_id", "owner_host", "workspace_id", "session_id"];
const drawerScopeKeys = [
  "kind",
  "owner_id",
  "owner_host",
  "note_id",
  "artifact_id",
];
const workspaceArtifactKeys = ["kind", ...scopeKeys, "artifact_id"];
const managedScope = (scope) =>
  ["drawer", "workspace_artifact"].includes(scope?.kind);
const validTransferScope = (scope) =>
  managedScope(scope) &&
  uuid(scope.artifact_id) &&
  fieldsFor(scope).every(
    (key) =>
      typeof scope[key] === "string" &&
      scope[key].length > 0 &&
      scope[key].length <= 200,
  ) &&
  (scope.kind === "drawer"
    ? uuid(scope.note_id)
    : uuid(scope.workspace_id) && uuid(scope.session_id));
const fieldsFor = (scope) =>
  scope?.kind === "drawer"
    ? drawerScopeKeys
    : scope?.kind === "workspace_artifact"
      ? workspaceArtifactKeys
      : scope?.kind === undefined
        ? scopeKeys
        : [];
const sameScope = (left, right) =>
  fieldsFor(left).length > 0 &&
  left?.kind === right?.kind &&
  fieldsFor(left).every((key) => left[key] === right?.[key]);
const unresolved = (record) =>
  ["processing", "accepted", "unknown"].includes(record.status);

// The same closed, bounded schema subset as artifact input; no secret fields.
export function validateArtifactSchema(
  schema,
  value,
  depth = 0,
  checkOnly = false,
) {
  if (!schema || depth > 8) fail("Invalid artifact schema");
  const allowed = {
    object: ["type", "properties", "required"],
    string: ["type", "enum", "maxLength"],
    number: ["type", "minimum", "maximum"],
    boolean: ["type"],
    array: ["type", "items", "maxItems"],
  }[schema.type];
  if (!allowed || Object.keys(schema).some((key) => !allowed.includes(key)))
    fail("Unsupported artifact schema");
  switch (schema.type) {
    case "object": {
      const fields = schema.properties;
      if (
        !fields ||
        Array.isArray(fields) ||
        typeof fields !== "object" ||
        Object.keys(fields).length > 64
      )
        fail("Invalid object schema");
      const required = schema.required ?? [];
      if (!Array.isArray(required) || required.some((key) => !own(fields, key)))
        fail("Invalid required fields");
      if (
        !checkOnly &&
        (!value ||
          typeof value !== "object" ||
          Array.isArray(value) ||
          Object.keys(value).some((key) => !own(fields, key)) ||
          required.some((key) => !own(value, key)))
      )
        fail("Input does not match registered fields");
      for (const [key, field] of Object.entries(fields)) {
        if (
          !key ||
          Buffer.byteLength(key) > 80 ||
          ["__proto__", "constructor", "prototype"].includes(key) ||
          /^(password|passwd|secret|credential|access_token|api_key)$/i.test(
            key,
          )
        )
          fail("Invalid or sensitive field");
        validateArtifactSchema(
          field,
          value?.[key],
          depth + 1,
          checkOnly || !own(value ?? {}, key),
        );
      }
      break;
    }
    case "string": {
      const max = schema.maxLength ?? 4000;
      if (!Number.isInteger(max) || max < 0 || max > 16000)
        fail("Invalid string limit");
      if (
        schema.enum &&
        (!Array.isArray(schema.enum) ||
          !schema.enum.length ||
          schema.enum.length > 100 ||
          schema.enum.some(
            (item) => typeof item !== "string" || [...item].length > max,
          ))
      )
        fail("Invalid choices");
      if (
        !checkOnly &&
        (typeof value !== "string" ||
          [...value].length > max ||
          (schema.enum && !schema.enum.includes(value)))
      )
        fail("Invalid string value");
      break;
    }
    case "number":
      if (
        ["minimum", "maximum"].some(
          (key) => schema[key] != null && !Number.isFinite(schema[key]),
        ) ||
        (schema.minimum != null &&
          schema.maximum != null &&
          schema.minimum > schema.maximum)
      )
        fail("Invalid numeric bounds");
      if (
        !checkOnly &&
        (!Number.isFinite(value) ||
          (schema.minimum != null && value < schema.minimum) ||
          (schema.maximum != null && value > schema.maximum))
      )
        fail("Invalid number value");
      break;
    case "boolean":
      if (!checkOnly && typeof value !== "boolean")
        fail("Invalid boolean value");
      break;
    case "array": {
      const max = schema.maxItems ?? 100;
      if (!Number.isInteger(max) || max < 0 || max > 10000)
        fail("Invalid array limit");
      validateArtifactSchema(schema.items, undefined, depth + 1, true);
      if (!checkOnly) {
        if (!Array.isArray(value) || value.length > max)
          fail("Invalid array value");
        for (const item of value)
          validateArtifactSchema(schema.items, item, depth + 1);
      }
    }
  }
  if (
    !checkOnly &&
    depth === 0 &&
    Buffer.byteLength(JSON.stringify(value)) > MAX_BYTES
  )
    fail("Artifact data too large", 413);
}

export function createArtifactChannels({ state, persist, runRule }) {
  state.artifactChannels ||= {};
  state.artifactRequests ||= {};
  state.artifactScopeEpochs ||= {};
  state.artifactClosedChannels ||= {};
  // An interrupted action is never automatically dispatched again.
  for (const record of Object.values(state.artifactRequests)) {
    if (record.status === "processing") record.status = "unknown";
    const channel = state.artifactChannels[record.channel_id];
    if (channel) {
      record.scope ??= structuredClone(channel.scope);
      record.workspace_epoch ??= channel.workspace_epoch ?? 0;
      record.generation ??= channel.generation;
      record.publishers ??= [...channel.publishers];
    }
  }
  // Reads wait for persistence and rollback before exposing a changed state.
  let writes = Promise.resolve();
  const locked = (callback) => {
    const pending = writes.then(callback);
    writes = pending.catch(() => {});
    return pending;
  };
  const ruleFor = (id) => {
    const rule = state.rules.find((item) => item.id === id);
    if (!rule?.enabled || (rule.kind && rule.kind !== "script"))
      fail("Enabled script rule required", 409);
    return rule;
  };
  const channelFor = (id) => {
    if (!name(id) || !own(state.artifactChannels, id))
      fail("Unknown artifact channel", 404);
    const channel = state.artifactChannels[id];
    if (!state.enabled || !channel.enabled)
      fail("Artifact channel is disabled", 409);
    if (
      managedScope(channel.scope) &&
      state.artifactScopeEpochs[
        lifecycleKey(
          "drawer",
          channel.scope.owner_host,
          channel.scope.artifact_id,
        )
      ]?.paused
    )
      fail("Drawer dashboard is archived", 409);
    return channel;
  };
  const describe = (channel) => {
    const actions = Object.fromEntries(
      Object.entries(channel.actions).map(([key, action]) => {
        ruleFor(action.rule_id);
        return [key, { label: action.label, schema: action.schema }];
      }),
    );
    return {
      channel_id: channel.id,
      version: hash([
        channel.generation,
        channel.scope,
        channel.data_schema,
        channel.publishers,
        channel.actions,
        Object.values(channel.actions).map((action) => ruleFor(action.rule_id)),
        ...(channel.drawer_move ? [channel.drawer_move.operation_id] : []),
        ...(channel.drawer_move?.recovery_generation
          ? [channel.drawer_move.recovery_generation]
          : []),
      ]),
      data_schema: channel.data_schema,
      actions,
    };
  };
  const scoped = (id, scope, version) => {
    const channel = channelFor(id);
    if (!scope || !sameScope(channel.scope, scope))
      fail("Wrong artifact channel scope", 403);
    const binding = describe(channel);
    if (version && version !== binding.version)
      fail("Artifact channel changed; register a new request", 409);
    return { channel, binding };
  };
  const publicRecord = (record) =>
    record
      ? {
          request_id: record.request_id,
          action: record.action,
          status: record.status,
          message: record.message ?? null,
        }
      : null;
  return {
    describe(id, scope, epoch) {
      return locked(() => {
        const result = scoped(id, scope);
        if (
          epoch !== undefined &&
          epoch !== (result.channel.workspace_epoch ?? 0)
        )
          fail("Artifact scope ended; configure a new channel", 409);
        return structuredClone(result.binding);
      });
    },
    inspect(id, scope) {
      return locked(() => {
        const { channel, binding } = scoped(id, scope);
        return structuredClone({
          binding,
          scope: channel.scope,
          publishers: channel.publishers,
          workspace_epoch: channel.workspace_epoch ?? 0,
          transferable:
            !Object.keys(channel.actions).length &&
            !Object.values(state.artifactRequests).some(
              (request) => request.channel_id === id && unresolved(request),
            ),
        });
      });
    },
    moveDrawer(id, input) {
      if (input?.scope?.kind !== "drawer") fail("Invalid Drawer move");
      return this.transfer(id, {
        ...input,
        target_scope: { ...input.scope, note_id: input.target_note_id },
      });
    },
    async transfer(id, input) {
      return locked(async () => {
        const target = input?.target_scope;
        const previousTargets = input?.previous_targets ?? [];
        if (
          !name(id) ||
          !own(state.artifactChannels, id) ||
          !uuid(input?.operation_id) ||
          typeof input.version !== "string" ||
          !validTransferScope(target) ||
          !Array.isArray(previousTargets) ||
          previousTargets.some(
            (scope) =>
              !validTransferScope(scope) ||
              scope.owner_id !== target.owner_id ||
              scope.owner_host !== target.owner_host ||
              scope.artifact_id !== target.artifact_id,
          )
        )
          fail("Invalid artifact transfer");
        const channel = state.artifactChannels[id];
        const move = {
          operation_id: input.operation_id,
          scope: input.scope,
          version: input.version,
          target_scope: target,
          ...(previousTargets.length
            ? { recovery_generation: previousTargets.length }
            : {}),
        };
        let recovering = false;
        if (channel.drawer_move?.operation_id === input.operation_id) {
          const currentGeneration =
            channel.drawer_move.recovery_generation ?? 0;
          const currentTarget = channel.drawer_move.target_scope ?? {
            ...channel.drawer_move.scope,
            note_id: channel.drawer_move.target_note_id,
          };
          if (
            !sameScope(channel.drawer_move.scope, input.scope) ||
            channel.drawer_move.version !== input.version ||
            previousTargets.length < currentGeneration
          )
            fail("Conflicting artifact transfer", 409);
          if (previousTargets.length === currentGeneration) {
            if (!sameScope(currentTarget, target))
              fail("Conflicting artifact transfer", 409);
            return structuredClone(describe(channel));
          }
          if (
            !sameScope(previousTargets[currentGeneration], currentTarget) ||
            !sameScope(channel.scope, currentTarget)
          )
            fail("Conflicting artifact recovery target", 409);
          recovering = true;
        }
        if (
          (!recovering && !sameScope(channel.scope, input.scope)) ||
          target.owner_id !== channel.scope.owner_id ||
          target.owner_host !== channel.scope.owner_host ||
          (managedScope(channel.scope) &&
            target.artifact_id !== channel.scope.artifact_id)
        )
          fail("Wrong artifact channel scope", 403);
        if (!recovering && describe(channel).version !== input.version)
          fail("Artifact channel changed; reload before moving", 409);
        if (
          Object.keys(channel.actions).length ||
          Object.values(state.artifactRequests).some(
            (request) => request.channel_id === id && unresolved(request),
          )
        )
          fail(
            "Only read-only dashboards without unfinished requests can transfer",
            409,
          );
        if (
          managedScope(channel.scope) &&
          state.artifactScopeEpochs[
            lifecycleKey(
              "drawer",
              channel.scope.owner_host,
              channel.scope.artifact_id,
            )
          ]?.deleted
        )
          fail("Artifact scope ended", 409);
        const previous = {
          scope: channel.scope,
          drawer_move: channel.drawer_move,
        };
        const history = Object.values(state.artifactRequests)
          .filter((request) => request.channel_id === id)
          .map((request) => [request, request.scope]);
        channel.scope = Object.fromEntries(
          fieldsFor(target).map((key) => [key, target[key]]),
        );
        channel.drawer_move = structuredClone(move);
        for (const [request] of history)
          request.scope = structuredClone(channel.scope);
        try {
          await persist();
        } catch (error) {
          Object.assign(channel, previous);
          for (const [request, scope] of history) request.scope = scope;
          throw error;
        }
        return structuredClone(describe(channel));
      });
    },
    async cleanupScope(input) {
      return locked(async () => {
        if (input?.type === "drawer_artifact_lifecycle") {
          if (
            typeof input.hostId !== "string" ||
            !input.hostId ||
            input.hostId.length > 200 ||
            !uuid(input.artifactId) ||
            !Number.isSafeInteger(input.revision) ||
            input.revision < 1 ||
            typeof input.paused !== "boolean" ||
            typeof input.deleted !== "boolean"
          )
            fail("Invalid Drawer artifact lifecycle event");
          const key = lifecycleKey("drawer", input.hostId, input.artifactId);
          const previous = state.artifactScopeEpochs[key];
          if (previous && input.revision < previous.revision) return;
          if (previous?.deleted && !input.deleted) return;
          if (
            previous &&
            input.revision === previous.revision &&
            (input.paused !== previous.paused ||
              input.deleted !== previous.deleted)
          )
            fail("Conflicting Drawer lifecycle revision", 409);
          if (previous && input.revision === previous.revision) return;
          const channels = { ...state.artifactChannels };
          const closed = { ...state.artifactClosedChannels };
          state.artifactScopeEpochs[key] = {
            revision: input.revision,
            paused: input.paused,
            deleted: input.deleted,
          };
          if (input.deleted)
            for (const [id, channel] of Object.entries(channels)) {
              if (
                managedScope(channel.scope) &&
                channel.scope.owner_host === input.hostId &&
                channel.scope.artifact_id === input.artifactId
              ) {
                delete state.artifactChannels[id];
                state.artifactClosedChannels[id] = true;
              }
            }
          try {
            await persist();
          } catch (error) {
            state.artifactChannels = channels;
            state.artifactClosedChannels = closed;
            if (previous) state.artifactScopeEpochs[key] = previous;
            else delete state.artifactScopeEpochs[key];
            throw error;
          }
          return;
        }
        if (
          !input ||
          typeof input !== "object" ||
          Array.isArray(input) ||
          typeof input.hostId !== "string" ||
          !input.hostId ||
          input.hostId.length > 200 ||
          typeof input.workspaceId !== "string" ||
          !input.workspaceId ||
          input.workspaceId.length > 200 ||
          (input.sessionId !== undefined &&
            (typeof input.sessionId !== "string" ||
              !input.sessionId ||
              input.sessionId.length > 200)) ||
          (!input.sessionId &&
            (!Number.isSafeInteger(input.epoch) || input.epoch < 1)) ||
          typeof input.deleted !== "boolean"
        )
          fail("Invalid artifact lifecycle event");
        if (
          input.preserve_channels !== undefined &&
          (!Array.isArray(input.preserve_channels) ||
            input.preserve_channels.length > 128 ||
            input.preserve_channels.some((id) => !name(id)))
        )
          fail("Invalid artifact transfer cleanup fence");
        const retained = new Set(input.preserve_channels ?? []);
        const key = input.sessionId
          ? lifecycleKey("session", input.hostId, input.sessionId)
          : lifecycleKey("workspace", input.hostId, input.workspaceId);
        const previousEpoch = state.artifactScopeEpochs[key];
        const ended = {
          epoch: Math.max(previousEpoch?.epoch ?? 0, input.epoch ?? 0),
          deleted: !!previousEpoch?.deleted || input.deleted,
        };
        const matches = (scope, epoch = 0) =>
          !managedScope(scope) &&
          scope?.owner_host === input.hostId &&
          scope.workspace_id === input.workspaceId &&
          (input.sessionId
            ? scope.session_id === input.sessionId
            : ended.deleted || epoch < ended.epoch);
        const channels = { ...state.artifactChannels };
        const closedChannels = { ...state.artifactClosedChannels };
        const requests = { ...state.artifactRequests };
        const changed = [];
        state.artifactScopeEpochs[key] = ended;
        for (const [id, channel] of Object.entries(channels)) {
          if (
            !retained.has(id) &&
            matches(channel.scope, channel.workspace_epoch)
          ) {
            delete state.artifactChannels[id];
            state.artifactClosedChannels[id] = true;
          }
        }
        for (const [id, record] of Object.entries(requests)) {
          if (retained.has(record.channel_id)) continue;
          const channel = channels[record.channel_id];
          if (
            !matches(record.scope, record.workspace_epoch) &&
            !(
              channel &&
              !state.artifactChannels[record.channel_id] &&
              (!record.generation || record.generation === channel.generation)
            )
          )
            continue;
          if (!unresolved(record)) delete state.artifactRequests[id];
          else {
            changed.push([record, record.retired, record.publishers]);
            record.retired = true;
            record.publishers ??= channel?.publishers ?? [];
          }
        }
        try {
          await persist();
        } catch (error) {
          state.artifactChannels = channels;
          state.artifactClosedChannels = closedChannels;
          state.artifactRequests = requests;
          if (previousEpoch) state.artifactScopeEpochs[key] = previousEpoch;
          else delete state.artifactScopeEpochs[key];
          for (const [record, retired, publishers] of changed) {
            record.retired = retired;
            record.publishers = publishers;
          }
          throw error;
        }
      });
    },
    async configure(input) {
      return locked(async () => {
        if (input?.scope?.kind === "workspace_artifact")
          fail(
            "Managed workspace artifacts require the checked transfer endpoint",
            403,
          );
        if (
          !name(input.id) ||
          input.sensitive !== false ||
          !input.scope ||
          !fieldsFor(input.scope).length ||
          fieldsFor(input.scope).some(
            (key) =>
              typeof input.scope[key] !== "string" ||
              !input.scope[key] ||
              input.scope[key].length > 200,
          )
        )
          fail("Explicit non-sensitive channel and scope required");
        if (input.scope.kind === "drawer") {
          const ended =
            state.artifactScopeEpochs[
              lifecycleKey(
                "drawer",
                input.scope.owner_host,
                input.scope.artifact_id,
              )
            ];
          if (
            !uuid(input.scope.note_id) ||
            !uuid(input.scope.artifact_id) ||
            ended?.deleted ||
            ended?.paused
          )
            fail("Drawer artifact scope ended or is archived", 409);
          if (!input.actions || Object.keys(input.actions).length)
            fail("Drawer artifacts are read-only", 400);
        }
        const epoch = input.workspace_epoch ?? 0;
        const ended =
          state.artifactScopeEpochs[
            lifecycleKey(
              "workspace",
              input.scope.owner_host,
              input.scope.workspace_id,
            )
          ];
        if (
          !Number.isSafeInteger(epoch) ||
          epoch < 0 ||
          ended?.deleted ||
          epoch < (ended?.epoch ?? 0) ||
          state.artifactScopeEpochs[
            lifecycleKey(
              "session",
              input.scope.owner_host,
              input.scope.session_id,
            )
          ]
        )
          fail("Artifact scope ended; configure a new channel", 409);
        if (
          !input.actions ||
          typeof input.actions !== "object" ||
          Array.isArray(input.actions) ||
          Object.keys(input.actions).length > 16
        )
          fail("At most 16 actions allowed");
        validateArtifactSchema(input.data_schema, undefined, 0, true);
        const actions = {};
        for (const [key, action] of Object.entries(input.actions)) {
          if (
            !name(key) ||
            !action ||
            typeof action.label !== "string" ||
            !action.label.trim() ||
            action.label.length > 120
          )
            fail("Invalid action");
          ruleFor(action.rule_id);
          if (action.schema?.type !== "object")
            fail("Action schema must be an object");
          validateArtifactSchema(action.schema, undefined, 0, true);
          actions[key] = {
            rule_id: action.rule_id,
            label: action.label,
            schema: action.schema,
          };
        }
        if (!Array.isArray(input.publishers) || input.publishers.length > 16)
          fail("Publisher rule list required");
        for (const id of input.publishers) ruleFor(id);
        if (
          !own(state.artifactChannels, input.id) &&
          Object.keys(state.artifactChannels).length >= 128
        )
          fail("Too many artifact channels");
        const previous = state.artifactChannels[input.id];
        const previouslyClosed = state.artifactClosedChannels[input.id];
        if (previous && !sameScope(previous.scope, input.scope))
          fail("Channel scope is immutable; use a new channel ID", 409);
        const channel = {
          id: input.id,
          generation:
            previous && (previous.workspace_epoch ?? 0) === epoch
              ? previous.generation
              : randomUUID(),
          workspace_epoch: epoch,
          scope: Object.fromEntries(
            fieldsFor(input.scope).map((key) => [key, input.scope[key]]),
          ),
          enabled: input.enabled === true,
          data_schema: input.data_schema,
          actions,
          publishers: input.publishers,
          revision: 0,
          updated_at: null,
          data: null,
        };
        state.artifactChannels[input.id] = channel;
        delete state.artifactClosedChannels[input.id];
        try {
          await persist();
        } catch (error) {
          if (previous) state.artifactChannels[input.id] = previous;
          else delete state.artifactChannels[input.id];
          if (previouslyClosed) state.artifactClosedChannels[input.id] = true;
          throw error;
        }
        return { channel_id: channel.id };
      });
    },
    async remove(id) {
      return locked(async () => {
        if (!name(id) || !own(state.artifactChannels, id))
          fail("Unknown artifact channel", 404);
        if (
          Object.values(state.artifactRequests).some(
            (record) =>
              record.channel_id === id &&
              !record.retired &&
              (!record.generation ||
                record.generation === state.artifactChannels[id].generation) &&
              unresolved(record),
          )
        )
          fail(
            "Resolve unfinished artifact requests before deleting the channel",
            409,
          );
        const channel = state.artifactChannels[id];
        delete state.artifactChannels[id];
        try {
          await persist();
        } catch (error) {
          state.artifactChannels[id] = channel;
          throw error;
        }
        return { channel_id: id };
      });
    },
    snapshot(id, scope, version, bindingId, requestId) {
      return locked(() => {
        const { channel } = scoped(id, scope, version);
        const record = requestId
          ? state.artifactRequests[requestId]
          : Object.values(state.artifactRequests).findLast(
              (item) => item.channel_id === id && item.binding_id === bindingId,
            );
        if (
          record &&
          (record.channel_id !== id || record.binding_id !== bindingId)
        )
          fail("Wrong request scope", 403);
        return structuredClone({
          revision: channel.revision,
          updated_at: channel.updated_at,
          data: channel.data,
          request: publicRecord(record),
        });
      });
    },
    async publish(ruleId, id, data, operationId) {
      return locked(async () => {
        const target = state.artifactChannels[id];
        if (
          managedScope(target?.scope) &&
          state.artifactScopeEpochs[
            lifecycleKey(
              "drawer",
              target.scope.owner_host,
              target.scope.artifact_id,
            )
          ]?.paused
        )
          return;
        // Ending a dashboard must not put its shared publisher Rule on a retry loop.
        if (
          !own(state.artifactChannels, id) &&
          own(state.artifactClosedChannels, id)
        )
          return;
        if (operationId) {
          const record = state.artifactRequests[operationId];
          if (!record) return;
          if (record.retired) return;
          if (
            record.generation &&
            record.generation !== state.artifactChannels[id]?.generation
          )
            return;
        }
        const channel = channelFor(id);
        if (!channel.publishers.includes(ruleId))
          fail("Rule is not a registered publisher", 403);
        validateArtifactSchema(channel.data_schema, data);
        const previous = {
          data: channel.data,
          revision: channel.revision,
          updated_at: channel.updated_at,
        };
        Object.assign(channel, {
          data: structuredClone(data),
          revision: channel.revision + 1,
          updated_at: new Date().toISOString(),
        });
        try {
          await persist();
        } catch (error) {
          Object.assign(channel, previous);
          throw error;
        }
      });
    },
    async complete(ruleId, id, requestId, status, message = null) {
      return locked(async () => {
        const record = state.artifactRequests[requestId];
        if (!record && own(state.artifactClosedChannels, id)) return null;
        if (!record || record.channel_id !== id)
          fail("Unknown artifact request", 404);
        const publishers = record.publishers ?? channelFor(id).publishers;
        if (!publishers?.includes(ruleId))
          fail("Rule is not a registered publisher", 403);
        if (!["completed", "failed", "cancelled"].includes(status))
          fail("Invalid completion state");
        if (!unresolved(record)) return publicRecord(record);
        const previous = { status: record.status, message: record.message };
        record.status = status;
        record.message =
          typeof message === "string" ? message.slice(0, 500) : null;
        if (record.retired) delete state.artifactRequests[requestId];
        try {
          await persist();
        } catch (error) {
          Object.assign(record, previous);
          state.artifactRequests[requestId] = record;
          throw error;
        }
        return publicRecord(record);
      });
    },
    async request(id, input) {
      if (managedScope(state.artifactChannels[id]?.scope))
        fail("Drawer artifacts are read-only", 403);
      let dispatch;
      const record = await locked(async () => {
        const { channel } = scoped(id, input.scope, input.version);
        const expiry = Date.parse(input.expires_at);
        if (
          !uuid(input.request_id) ||
          !uuid(input.binding_id) ||
          !Number.isFinite(expiry) ||
          expiry <= Date.now() ||
          expiry > Date.now() + 10 * 3600000
        )
          fail("Invalid or expired request");
        if (!name(input.action) || !own(channel.actions, input.action))
          fail("Unregistered artifact action", 403);
        const action = channel.actions[input.action];
        const rule = structuredClone(ruleFor(action.rule_id));
        validateArtifactSchema(action.schema, input.data);
        const fingerprint = hash([
          id,
          input.scope,
          input.version,
          input.binding_id,
          input.action,
          input.data,
        ]);
        const previous = state.artifactRequests[input.request_id];
        if (previous) {
          if (previous.fingerprint !== fingerprint)
            fail("Request ID already used with different data", 409);
          return publicRecord(previous);
        }
        for (const [key, item] of Object.entries(state.artifactRequests)) {
          if (Date.parse(item.expires_at) < Date.now() && !unresolved(item))
            delete state.artifactRequests[key];
        }
        if (Object.keys(state.artifactRequests).length >= 4096)
          fail("Too many artifact requests", 429);
        // One in-flight operation per mounted binding also prevents double clicks.
        if (
          Object.values(state.artifactRequests).some(
            (item) => item.binding_id === input.binding_id && unresolved(item),
          )
        )
          fail(
            "An artifact request is still running or its outcome is unknown. Check the automation result.",
            409,
          );
        const entry = {
          request_id: input.request_id,
          channel_id: id,
          binding_id: input.binding_id,
          action: input.action,
          fingerprint,
          expires_at: input.expires_at,
          scope: structuredClone(channel.scope),
          workspace_epoch: channel.workspace_epoch ?? 0,
          generation: channel.generation,
          publishers: [...channel.publishers],
          status: "processing",
          message: null,
        };
        state.artifactRequests[input.request_id] = entry;
        try {
          await persist();
        } catch (error) {
          entry.status = "unknown";
          throw error;
        }
        dispatch = {
          rule,
          event: {
            source: "artifact",
            type: "request",
            id: input.request_id,
            request_id: input.request_id,
            channel_id: id,
            action: input.action,
            data: structuredClone(input.data),
            scope: structuredClone(input.scope),
          },
        };
        return entry;
      });
      if (!dispatch) return record;
      // This calls the existing trusted rule executor, without its automatic retry queue.
      try {
        const result = await runRule(dispatch.rule, dispatch.event);
        await locked(async () => {
          if (record.status !== "processing") return;
          record.status = [
            "accepted",
            "completed",
            "failed",
            "cancelled",
          ].includes(result?.status)
            ? result.status
            : "unknown";
          record.message =
            record.status === "unknown"
              ? "The rule did not confirm completion. Check the automation result."
              : null;
          if (record.retired && !unresolved(record))
            delete state.artifactRequests[record.request_id];
          try {
            await persist();
          } catch (error) {
            record.status = "unknown";
            state.artifactRequests[record.request_id] = record;
            throw error;
          }
        });
      } catch {
        await locked(async () => {
          if (record.status === "processing") {
            record.status = "unknown";
            record.message =
              "The request failed or its outcome is unknown. Check the automation result before starting new work.";
            await persist();
          }
        });
      }
      return locked(() => publicRecord(record));
    },
  };
}
