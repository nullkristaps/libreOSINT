import { Injectable, computed, inject, signal } from '@angular/core';
import { AppendNoteArgs, ChatMessage, ChatMeta, ChatStep, CreateOrLinkArgs, Proposal, PROPOSAL_ID_PREFIX } from '../models/chat';
import {
  CREATE_TOOL,
  MAX_COVERAGE_NUDGES,
  MAX_TOOL_STEPS,
  MAX_TOOL_STEPS_THOROUGH,
  NOTE_TOOL,
  OllamaTool,
  buildSystemPrompt,
  buildTools,
  coverageGaps,
  coverageNudge,
  isFreeTextTransform,
  mentionedEntities,
  ranKey,
} from '../models/chat-context';
import { ENTITY_TYPES, Entity, EntityType, JsonValue, isEntityType } from '../models/entity';
import { normalizeValue } from '../models/normalize';
import { TransformManifestEntry, TransformResponse } from '../models/transform';
import { ChatSettings } from './chat-settings';
import { ConsoleLog } from './console-log';
import { GraphStore } from './graph-store';
import { AI_TAG, GraphTools, IngestResult } from './graph-tools';
import { BridgeError, TauriBridge } from './tauri-bridge';
import { TransformService, newJobId } from './transform-service';

interface OllamaToolCall {
  id?: string;
  function: { name: string; arguments: Record<string, unknown> | string };
}
interface OllamaMessage {
  role: 'system' | 'user' | 'assistant' | 'tool';
  content: string;
  thinking?: string;
  tool_calls?: OllamaToolCall[];
  tool_name?: string;
  tool_call_id?: string;
}
interface OllamaChatResponse {
  message?: OllamaMessage;
  error?: string;
}
interface HistoryMessage {
  role: 'user' | 'assistant';
  content: string;
}
/** Content block of a Claude Code assistant event. */
interface ClaudeBlock {
  type: string;
  text?: string;
  thinking?: string;
}
/** One AI turn, shared by both providers. */
interface Turn {
  replyId: string;
  prompt: string;
  history: HistoryMessage[];
  manifest: TransformManifestEntry[];
  tools: OllamaTool[];
  system: string;
  thorough: boolean;
  maxSteps: number;
  /** Entity ids on the graph before the turn (for the coverage check). */
  before: ReadonlySet<string>;
}

/** Separator in branch (Collection) names, as the transforms write them: "News · example.com". */
const COLLECTION_SEP = ' · ';

const SUBJECT_TYPES: EntityType[] = ['Domain', 'Organization', 'Person'];

const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const HISTORY_MESSAGES = 20;
/** Claude calls several tools per step; its limit counts calls, not rounds. */
const CLAUDE_CALLS_PER_STEP = 3;
const MAX_TOOL_RESULT_CHARS = 12000;

class CancelledError extends Error {}

/**
 * AI Investigator: multi-turn tool calling over the transform registry and the graph, on Ollama or the
 * user's own Claude Code.
 * Conversation state lives here and is saved in the `.case` file by CaseFile.
 */
@Injectable({ providedIn: 'root' })
export class ChatService {
  private readonly bridge = inject(TauriBridge);
  private readonly settings = inject(ChatSettings);
  private readonly store = inject(GraphStore);
  private readonly tools = inject(GraphTools);
  private readonly transforms = inject(TransformService);
  private readonly log = inject(ConsoleLog);

  readonly messages = signal<ChatMessage[]>([]);
  readonly busy = signal(false);
  /** Text waiting in the input box (e.g. pre-filled by "Ask AI about this"). */
  readonly draft = signal('');
  readonly pendingProposals = computed(() =>
    this.messages().reduce((n, m) => n + (m.meta?.proposals.filter((p) => p.status === 'pending').length ?? 0), 0),
  );
  /** Fired after an assistant turn finishes (used for autosave). */
  onTurnComplete?: () => void;

  private cancelled = false;
  /** Bumped when the conversation is replaced (case opened/new, chat cleared): older turns must not touch it. */
  private generation = 0;
  /** ranKey()s of the lookups run in the current turn (for the coverage check). */
  private ran = new Set<string>();
  private readonly activeJobs = new Set<string>();
  /** Proposals being applied right now (dependencies included), to stop on cycles. */
  private readonly applying = new Set<string>();

  load(messages: ChatMessage[] | undefined): void {
    this.cancel();
    this.generation++;
    this.messages.set((messages ?? []).map((m) => (m.meta?.status === 'running' ? { ...m, meta: { ...m.meta, status: 'cancelled' } } : m)));
  }

  clear(): void {
    this.cancel();
    this.generation++;
    this.messages.set([]);
    this.store.dirty.set(true);
  }

  cancel(): void {
    if (!this.busy()) return;
    this.cancelled = true;
    for (const job of this.activeJobs) void this.bridge.cancelJob(job);
  }

  async send(text: string): Promise<void> {
    const prompt = text.trim();
    if (!prompt || this.busy()) return;
    const claude = this.settings.provider() === 'claude-code';
    if (claude && !this.bridge.isTauri) {
      this.log.log('warn', 'ai', 'Claude Code needs the desktop app (npm run tauri dev)');
      return;
    }
    if (!claude && !this.settings.model()) {
      this.log.log('warn', 'ai', 'Pick an Ollama model in the AI Chat settings first');
      return;
    }
    const model = this.settings.modelLabel();

    const history: HistoryMessage[] = this.messages()
      .filter((m) => m.content.trim())
      .slice(-HISTORY_MESSAGES)
      .map((m) => ({ role: m.role, content: m.content }));
    const user = this.newMessage('user', prompt, null);
    const reply = this.newMessage('assistant', '', { status: 'running', model, steps: [], proposals: [] });
    this.messages.update((ms) => [...ms, user, reply]);
    this.store.dirty.set(true);
    this.busy.set(true);
    this.cancelled = false;
    const generation = this.generation;
    const current = () => generation === this.generation;
    // Everything this turn changes on the graph is one undo step.
    this.store.beginGroup(`AI: ${prompt.length > 40 ? `${prompt.slice(0, 40)}…` : prompt}`);

    try {
      await this.transforms.ensureLoaded();
      const manifest = this.transforms.transforms();
      const thorough = this.settings.depth() === 'thorough';
      const turn: Turn = {
        replyId: reply.id,
        prompt,
        history,
        manifest,
        tools: buildTools(manifest, { autoApply: this.settings.autoApply() }),
        system: buildSystemPrompt(
          { entities: this.store.entities(), edges: this.store.edges(), selectedIds: this.store.selectedIds() },
          { autoApply: this.settings.autoApply(), transforms: manifest },
        ),
        thorough,
        maxSteps: thorough ? MAX_TOOL_STEPS_THOROUGH : MAX_TOOL_STEPS,
        before: new Set(this.store.entities().keys()),
      };
      this.ran = new Set();
      const final = claude ? await this.runClaudeCode(turn) : await this.runOllama(turn);
      if (current()) this.finish(reply.id, { status: 'done' }, final?.trim() || '(The model returned no text.)');
    } catch (err) {
      if (!current()) {
        // The case was switched or the chat cleared mid-turn: this turn's conversation is gone.
      } else if (err instanceof CancelledError || (err as BridgeError).kind === 'cancelled') {
        this.finish(reply.id, { status: 'cancelled' }, this.contentOf(reply.id) || 'Cancelled.');
      } else {
        const message = (err as Error).message;
        this.log.log('error', 'ai', message);
        this.finish(reply.id, { status: 'error', error: message }, this.contentOf(reply.id));
      }
    } finally {
      const mine = current();
      if (mine) this.store.endGroup(); // a case load already reset the undo grouping
      this.busy.set(false);
      this.activeJobs.clear();
      if (mine) this.onTurnComplete?.(); // never autosave the newly opened case
    }
  }

  /** Ollama: this app runs the tool loop, one /api/chat round per step. */
  private async runOllama(t: Turn): Promise<string> {
    const model = this.settings.model();
    const convo: OllamaMessage[] = [
      { role: 'system', content: t.system },
      ...t.history.map((m) => ({ role: m.role, content: m.content }) as OllamaMessage),
      { role: 'user', content: t.prompt },
    ];
    let nudges = 0;
    for (let step = 0; step <= t.maxSteps; step++) {
      const lastRound = step === t.maxSteps;
      if (lastRound) {
        convo.push({ role: 'user', content: 'Tool step limit reached. Summarize what you found so far without calling tools.' });
      }
      const thinking = this.addStep(t.replyId, {
        kind: 'thinking',
        name: step === 0 ? 'Thinking' : lastRound ? 'Summarizing' : `Thinking · step ${step + 1}`,
        status: 'running',
      });
      const res = await this.callOllama({
        model,
        messages: convo,
        ...(lastRound ? {} : { tools: t.tools }),
        options: { temperature: 0 },
      });
      const msg = res.message ?? { role: 'assistant', content: '' };
      const calls = lastRound ? [] : (msg.tool_calls ?? []);
      this.updateStep(t.replyId, thinking, {
        status: 'done',
        detail: msg.thinking?.trim() || undefined,
        summary: calls.length ? `${calls.length} tool call${calls.length > 1 ? 's' : ''}` : 'answer ready',
      });
      convo.push({ role: 'assistant', content: msg.content ?? '', ...(calls.length ? { tool_calls: calls } : {}) });
      if (!calls.length) {
        // Small models stop after the first result. In thorough mode, send them back while leads are unchecked.
        const gaps =
          t.thorough && nudges < MAX_COVERAGE_NUDGES && step < t.maxSteps - 1 ? this.coverage(t.prompt, t.before, t.manifest) : [];
        if (gaps.length) {
          nudges++;
          this.addCoverageStep(t.replyId, gaps);
          convo.push({ role: 'user', content: coverageNudge(gaps) });
          continue;
        }
        return msg.content ?? '';
      }
      for (const call of calls) {
        const result = await this.runTool(t.replyId, call);
        convo.push({
          role: 'tool',
          tool_name: call.function.name,
          ...(call.id ? { tool_call_id: call.id } : {}),
          content: clipJson(result),
        });
      }
    }
    return '';
  }

  /**
   * Claude Code: the user's own `claude` CLI runs the tool loop with their Claude subscription and calls
   * this app's tools through a private MCP server (see src-tauri/src/claude_code). Coverage nudges go to
   * the same Claude Code process as follow-up messages.
   */
  private async runClaudeCode(t: Turn): Promise<string> {
    const jobId = newJobId('claude');
    this.activeJobs.add(jobId);
    const maxCalls = t.maxSteps * CLAUDE_CALLS_PER_STEP;
    const results: Record<string, unknown>[] = [];
    let ended = false;
    let fatal: Error | null = null;
    let signedOut = false;
    let wake: (() => void) | null = null;
    const notify = () => {
      const w = wake;
      wake = null;
      w?.();
    };

    // One "Thinking" step per model round; a round ends when its tool results go back to the model.
    let round = 0;
    let stepId = '';
    let stepAnswered = false;
    let roundCalls = 0;
    let roundThought = '';
    const startRound = (name?: string) => {
      round++;
      stepId = this.addStep(t.replyId, {
        kind: 'thinking',
        name: name ?? (round === 1 ? 'Thinking' : `Thinking · step ${round}`),
        status: 'running',
      });
      stepAnswered = false;
      roundCalls = 0;
      roundThought = '';
    };
    startRound();

    let toolCalls = 0;
    const offEvent = await this.bridge.onClaudeEvent(({ job_id, event }) => {
      if (job_id !== jobId) return;
      if (event.type === 'system' && event.subtype === 'init') {
        const servers = (event['mcp_servers'] as { name: string; status: string }[] | undefined) ?? [];
        const ours = servers.find((s) => s.name === 'libreosint');
        if (ours?.status !== 'connected') {
          fatal = new Error(`Claude Code could not connect to libreOSINT's tools (${ours?.status ?? 'not listed'}).`);
          notify();
        }
        if (typeof event['model'] === 'string') this.patchMeta(t.replyId, (m) => ({ ...m, model: `Claude Code · ${event['model']}` }));
      } else if (event.type === 'assistant') {
        if (event['error'] === 'authentication_failed') signedOut = true;
        const blocks = ((event['message'] as { content?: ClaudeBlock[] } | undefined)?.content ?? []) as ClaudeBlock[];
        for (const b of blocks) {
          if (b.type === 'thinking' && b.thinking?.trim()) roundThought += `${roundThought ? '\n' : ''}${b.thinking.trim()}`;
          if (b.type === 'tool_use') roundCalls++;
        }
        // A round's blocks arrive as separate events; each one refreshes the same step.
        stepAnswered = true;
        this.updateStep(t.replyId, stepId, {
          status: 'done',
          detail: roundThought || undefined,
          summary: roundCalls ? `${roundCalls} tool call${roundCalls > 1 ? 's' : ''}` : 'answer ready',
        });
      } else if (event.type === 'user' && stepAnswered) {
        startRound(); // tool results went back: the model is working on the next step
      } else if (event.type === 'result') {
        results.push(event);
        notify();
      }
    });
    const offCall = await this.bridge.onClaudeToolCall((call) => {
      if (call.job_id !== jobId) return;
      void (async () => {
        let text: string;
        let isError = false;
        if (++toolCalls > maxCalls) {
          text = 'Tool step limit reached. Do not call more tools; summarize what you found so far.';
          isError = true;
        } else {
          try {
            const result = await this.runTool(t.replyId, { function: { name: call.name, arguments: call.arguments } });
            text = clipJson(result);
            isError = !!result && typeof result === 'object' && 'error' in result;
          } catch {
            text = 'cancelled';
            isError = true;
          }
        }
        await this.bridge.claudeCodeToolResult(call.call_id, text, isError).catch(() => undefined);
      })();
    });

    let closed = false;
    try {
      const run = this.bridge
        .claudeCodeRun(jobId, this.settings.claudePath(), {
          prompt: withHistory(t.history, t.prompt),
          system_prompt: t.system,
          tools: t.tools.map((x) => ({ name: x.function.name, description: x.function.description, input_schema: x.function.parameters })),
          model: this.settings.claudeModel() || undefined,
          effort: t.thorough ? 'high' : 'medium',
        })
        .finally(() => {
          ended = true;
          notify();
        });
      run.catch(() => undefined); // awaited below; don't report it as unhandled meanwhile
      let nudges = 0;
      for (;;) {
        while (!results.length && !ended && !fatal) await new Promise<void>((r) => (wake = r));
        this.throwIfCancelled();
        if (fatal) throw fatal;
        const res = results.shift();
        if (!res) {
          await run; // rejects with Claude Code's own error
          throw new Error('Claude Code stopped before answering.');
        }
        const answer = typeof res['result'] === 'string' ? res['result'] : '';
        if (res['is_error']) throw new Error(claudeErrorMessage(answer, signedOut));
        const gaps =
          t.thorough && nudges < MAX_COVERAGE_NUDGES && toolCalls < maxCalls ? this.coverage(t.prompt, t.before, t.manifest) : [];
        if (gaps.length) {
          nudges++;
          this.addCoverageStep(t.replyId, gaps);
          startRound();
          await this.bridge.claudeCodeSend(jobId, coverageNudge(gaps));
          continue;
        }
        closed = await this.bridge.claudeCodeClose(jobId);
        await run;
        return answer;
      }
    } finally {
      offEvent();
      offCall();
      // On errors the process is still waiting for input: stop it.
      if (!closed) await this.bridge.cancelJob(jobId).catch(() => undefined);
      this.activeJobs.delete(jobId);
    }
  }

  private addCoverageStep(messageId: string, gaps: string[]): void {
    this.addStep(messageId, {
      kind: 'thinking',
      name: 'Coverage check',
      status: 'done',
      summary: `${gaps.length} lookup${gaps.length > 1 ? 's' : ''} not run yet · continuing`,
      detail: gaps.join('\n'),
    });
  }

  // --- review mode ------------------------------------------------------------------
  applyProposal(messageId: string, proposalId: string): void {
    this.store.group('Apply AI proposal', () => this.applyProposalInner(messageId, proposalId));
  }

  private applyProposalInner(messageId: string, proposalId: string): void {
    const msg = this.messages().find((m) => m.id === messageId);
    const p = msg?.meta?.proposals.find((x) => x.id === proposalId);
    if (!msg || !p || p.status === 'applied' || p.status === 'dismissed') return;
    // A model can name a proposal as its own source (ids are guessable), or two as each other's.
    if (this.applying.has(proposalId)) throw new Error(`circular dependency on ${proposalId}`);
    this.applying.add(proposalId);
    try {
      if (p.kind === 'entity') {
        const source_id = p.args.source_id ? this.resolveId(p.args.source_id, true) : undefined;
        const r = this.tools.createOrLink({ ...p.args, source_id });
        this.setProposal(messageId, proposalId, { status: 'applied', applied_entity_id: r.entity_id, error: undefined });
        this.store.select(r.entity_id);
      } else {
        this.tools.appendNote({ ...p.args, entity_id: this.resolveId(p.args.entity_id, true)! });
        this.setProposal(messageId, proposalId, { status: 'applied', error: undefined });
      }
    } catch (err) {
      this.setProposal(messageId, proposalId, { status: 'error', error: (err as Error).message });
    } finally {
      this.applying.delete(proposalId);
    }
  }

  applyAll(messageId: string): void {
    const msg = this.messages().find((m) => m.id === messageId);
    this.store.group('Apply all AI proposals', () => {
      for (const p of msg?.meta?.proposals ?? []) if (p.status === 'pending' || p.status === 'error') this.applyProposal(messageId, p.id);
    });
  }

  dismissProposal(messageId: string, proposalId: string): void {
    this.setProposal(messageId, proposalId, { status: 'dismissed' });
  }

  /** Map a proposal placeholder to its real entity id, applying the proposal first if needed. */
  private resolveId(id: string, applyDeps: boolean): string | undefined {
    if (!id.startsWith(PROPOSAL_ID_PREFIX)) return id;
    for (const m of this.messages()) {
      const p = m.meta?.proposals.find((x) => x.id === id);
      if (p?.kind !== 'entity') continue;
      if (p.status !== 'applied' && applyDeps) this.applyProposal(m.id, p.id);
      const again = this.messages()
        .find((x) => x.id === m.id)
        ?.meta?.proposals.find((x) => x.id === id);
      if (again?.kind === 'entity' && again.applied_entity_id) return again.applied_entity_id;
      throw new Error(`depends on ${id}, which could not be applied`);
    }
    throw new Error(`unknown proposal ${id}`);
  }

  // --- tools ------------------------------------------------------------------------
  private async runTool(messageId: string, call: OllamaToolCall): Promise<unknown> {
    const name = call.function?.name ?? '?';
    const args = parseArgs(call.function?.arguments);
    const stepId = this.addStep(messageId, { kind: 'tool', name, status: 'running', args: args as Record<string, JsonValue> });
    try {
      let result: unknown;
      let summary: string;
      if (name === CREATE_TOOL || name === NOTE_TOOL) {
        ({ result, summary } = this.graphTool(messageId, name, args));
      } else if (this.transforms.transforms().some((t) => t.id === name)) {
        ({ result, summary } = await this.lookupTool(name, args));
      } else {
        throw new Error(`unknown tool "${name}"`);
      }
      this.throwIfCancelled();
      this.updateStep(messageId, stepId, { status: 'done', summary, detail: clipJson(result, 4000) });
      return result;
    } catch (err) {
      if (err instanceof CancelledError || (err as BridgeError).kind === 'cancelled') {
        this.updateStep(messageId, stepId, { status: 'cancelled', summary: 'cancelled' });
        throw new CancelledError();
      }
      const message = (err as Error).message;
      this.updateStep(messageId, stepId, { status: 'error', summary: message, detail: `Error: ${message}` });
      return { error: message };
    }
  }

  private graphTool(messageId: string, name: string, args: Record<string, unknown>): { result: unknown; summary: string } {
    if (name === CREATE_TOOL) {
      const a = args as unknown as CreateOrLinkArgs;
      if (!isEntityType(String(a.entity_type))) throw new Error(`entity_type must be one of the entity types: ${ENTITY_TYPES.join(', ')}`);
      if (typeof a.value !== 'string' || !a.value.trim()) throw new Error('value is required');
      if (!this.settings.autoApply()) {
        const id = this.addProposal(messageId, { kind: 'entity', args: a });
        return {
          result: {
            status: 'proposed_for_review',
            proposal_id: id,
            note: 'Not on the graph yet; the user will review it. You may use proposal_id as source_id/entity_id.',
          },
          summary: `proposed ${a.entity_type} ${a.value}`,
        };
      }
      const source_id = a.source_id ? this.resolveId(a.source_id, false) : undefined;
      const r = this.tools.createOrLink({ ...a, source_id });
      return {
        result: { status: 'applied', ...r },
        summary: `${r.created ? 'added' : 'updated'} ${a.entity_type} ${a.value}${r.edge_label ? ` (${r.edge_label})` : r.warning ? ' (unlinked: source not found)' : ''}`,
      };
    }
    const a = args as unknown as AppendNoteArgs;
    if (!a.entity_id || !a.note_markdown?.trim()) throw new Error('entity_id and note_markdown are required');
    if (!this.settings.autoApply()) {
      const id = this.addProposal(messageId, { kind: 'note', args: a });
      return { result: { status: 'proposed_for_review', proposal_id: id }, summary: `proposed note on ${this.labelOf(a.entity_id)}` };
    }
    const r = this.tools.appendNote({ ...a, entity_id: this.resolveId(a.entity_id, false)! });
    return { result: { status: 'applied', ...r }, summary: `note added to ${this.labelOf(r.entity_id)}` };
  }

  private async lookupTool(name: string, args: Record<string, unknown>): Promise<{ result: unknown; summary: string }> {
    const entry = this.transforms.transforms().find((t) => t.id === name)!;
    const value = String(args['value'] ?? '').trim();
    if (!value) throw new Error('value is required');
    const type = this.pickType(value, args['entity_type'], entry.input_types);
    const { input, params } = isFreeTextTransform(entry) ? this.searchInput(value, type) : { input: { type, value }, params: undefined };
    // Auto-apply: like a manual "Run lookup", results land on the graph, linked from the looked-up entity
    // (created first if the model is looking up something that isn't on the graph yet).
    const target = this.settings.autoApply()
      ? (this.tools.findEntity(input.value, input.type) ??
        this.store.upsertEntity({ type: input.type, value: input.value, properties: input.properties, tags: [AI_TAG] }).entity)
      : undefined;
    const jobId = newJobId('ai');
    this.activeJobs.add(jobId);
    try {
      for (const key of [target?.id, input.value, value, params?.['query']]) {
        if (typeof key === 'string' && key) this.ran.add(ranKey(name, key));
      }
      const res = await this.transforms.run(
        name,
        { type: input.type, value: target?.value ?? input.value, id: target?.id, properties: target?.properties ?? input.properties },
        { jobId, params, byAi: true },
      );
      this.throwIfCancelled();
      let added: IngestResult | undefined;
      if (target && this.store.entities().has(target.id)) added = this.tools.ingestTransform(target.id, name, res);
      const n = res.entities.length;
      const summary = `${n} result${n === 1 ? '' : 's'}${added ? ` · ${added.created} new on graph` : ''}`;
      return { result: summarizeTransform(res, added, target?.id), summary };
    } finally {
      this.activeJobs.delete(jobId);
    }
  }

  /**
   * What a free-text search (web/news) runs on. Models pass sentences like "example.com founders" and often
   * label them with an entity type; a sentence is not a Domain, so:
   * - a query that is exactly a graph entity runs on that entity;
   * - a query that mentions a graph entity runs on it with the whole query as the search, so results attach there;
   * - otherwise a value valid for the type becomes that entity (e.g. a person's name);
   * - anything else gets its own "Search · <query>" branch.
   */
  private searchInput(
    query: string,
    type: EntityType,
  ): { input: { type: EntityType; value: string; properties?: Record<string, JsonValue> }; params?: Record<string, JsonValue> } {
    const exact = this.tools.findEntity(query, type) ?? this.tools.findEntity(query);
    if (exact) return { input: exact };
    const mentioned = mentionedEntities(query, this.store.entities().values())[0];
    if (mentioned) return { input: mentioned, params: { query } };
    try {
      normalizeValue(type, query);
      if (type !== 'Collection') return { input: { type, value: query } };
    } catch {
      /* not a valid value of that type: fall through to a search branch */
    }
    return { input: { type: 'Collection', value: `Search${COLLECTION_SEP}${query}`, properties: { category: 'Search', query } } };
  }

  /** Lookups a thorough investigation of this request would still run (see coverageGaps). */
  private coverage(prompt: string, before: ReadonlySet<string>, manifest: TransformManifestEntry[]): string[] {
    const entities = this.store.entities();
    const fresh = [...entities.values()].filter((e) => !before.has(e.id) && e.tags.includes(AI_TAG));
    const subjects = new Map<string, Entity>();
    for (const id of this.store.selectedIds()) if (entities.has(id)) subjects.set(id, entities.get(id)!);
    for (const e of mentionedEntities(prompt, entities.values()).slice(0, 3)) subjects.set(e.id, e);
    // Empty graph: the AI's first additions are the subject.
    if (!subjects.size) for (const e of fresh.filter((x) => SUBJECT_TYPES.includes(x.type)).slice(0, 2)) subjects.set(e.id, e);
    return coverageGaps({
      subjects: [...subjects.values()],
      leads: fresh.filter((e) => !subjects.has(e.id)),
      transforms: manifest,
      ran: this.ran,
      edges: this.store.edges(),
    });
  }

  /** Use the model's entity_type if valid, else the type of a matching graph entity, else the first input type. */
  private pickType(value: string, requested: unknown, allowed: EntityType[]): EntityType {
    if (typeof requested === 'string' && (allowed as string[]).includes(requested)) return requested as EntityType;
    const onGraph = [...this.store.entities().values()].find((e) => e.value === value && allowed.includes(e.type));
    return onGraph?.type ?? allowed[0];
  }

  private async callOllama(body: Record<string, unknown>): Promise<OllamaChatResponse> {
    this.throwIfCancelled();
    const jobId = newJobId('llm');
    this.activeJobs.add(jobId);
    try {
      const res = await this.bridge.ollamaChat<OllamaChatResponse>(jobId, this.settings.url(), body);
      this.throwIfCancelled();
      if (res.error) throw new Error(`Ollama: ${res.error}`);
      return res;
    } finally {
      this.activeJobs.delete(jobId);
    }
  }

  private throwIfCancelled(): void {
    if (this.cancelled) throw new CancelledError();
  }

  // --- message state ----------------------------------------------------------------
  private newMessage(role: 'user' | 'assistant', content: string, meta: ChatMeta | null): ChatMessage {
    return { id: crypto.randomUUID(), role, content, created_at: new Date().toISOString(), meta };
  }

  private patchMeta(id: string, fn: (meta: ChatMeta) => ChatMeta, content?: string): void {
    this.messages.update((ms) =>
      ms.map((m) => (m.id === id && m.meta ? { ...m, meta: fn(m.meta), ...(content !== undefined ? { content } : {}) } : m)),
    );
  }

  private addStep(messageId: string, step: Omit<ChatStep, 'id'>): string {
    const id = crypto.randomUUID();
    this.patchMeta(messageId, (meta) => ({ ...meta, steps: [...meta.steps, { id, ...step }] }));
    return id;
  }

  private updateStep(messageId: string, stepId: string, patch: Partial<ChatStep>): void {
    this.patchMeta(messageId, (meta) => ({ ...meta, steps: meta.steps.map((s) => (s.id === stepId ? { ...s, ...patch } : s)) }));
  }

  private addProposal(messageId: string, p: { kind: 'entity'; args: CreateOrLinkArgs } | { kind: 'note'; args: AppendNoteArgs }): string {
    const n = this.messages().reduce((acc, m) => acc + (m.meta?.proposals.length ?? 0), 0) + 1;
    const id = `${PROPOSAL_ID_PREFIX}${n}`;
    this.patchMeta(messageId, (meta) => ({ ...meta, proposals: [...meta.proposals, { id, status: 'pending', ...p } as Proposal] }));
    return id;
  }

  private setProposal(messageId: string, proposalId: string, patch: Partial<Proposal>): void {
    this.patchMeta(messageId, (meta) => ({
      ...meta,
      proposals: meta.proposals.map((p) => (p.id === proposalId ? ({ ...p, ...patch } as Proposal) : p)),
    }));
    this.store.dirty.set(true);
  }

  private finish(messageId: string, patch: Partial<ChatMeta>, content: string): void {
    this.patchMeta(
      messageId,
      (meta) => ({
        ...meta,
        ...patch,
        steps: meta.steps.map((s) => (s.status === 'running' ? { ...s, status: 'cancelled' as const } : s)),
      }),
      content,
    );
    this.store.dirty.set(true);
  }

  private contentOf(id: string): string {
    return this.messages().find((m) => m.id === id)?.content ?? '';
  }

  /** Label for an entity reference as the model gives it: an entity id, an entity value, or a proposal id. */
  labelOf(ref: string | undefined): string {
    if (!ref) return '';
    if (ref.startsWith(PROPOSAL_ID_PREFIX)) {
      for (const m of this.messages()) {
        const p = m.meta?.proposals.find((x) => x.id === ref);
        if (p?.kind === 'entity') return `${p.args.value} (proposed)`;
      }
      return ref;
    }
    const found = this.tools.findEntity(ref);
    if (found) return found.value;
    return UUID.test(ref) ? 'unknown entity' : ref;
  }
}

/** Earlier turns go into the first message: each Claude Code run starts fresh and saves nothing. */
export function withHistory(history: HistoryMessage[], prompt: string): string {
  if (!history.length) return prompt;
  const earlier = history.map((m) => `${m.role === 'user' ? 'User' : 'Assistant'}: ${m.content}`).join('\n\n');
  return `Earlier in this conversation:\n\n${earlier}\n\n---\n\nNew request:\n${prompt}`;
}

export function claudeErrorMessage(text: string, signedOut: boolean): string {
  if (signedOut || /not logged in|please run \/login/i.test(text)) {
    return 'Claude Code is not signed in. Run `claude auth login` in a terminal (or start `claude` and type /login), then try again.';
  }
  return `Claude Code: ${text || 'the request failed'}`;
}

function parseArgs(raw: Record<string, unknown> | string | undefined): Record<string, unknown> {
  if (!raw) return {};
  if (typeof raw === 'string') {
    try {
      const parsed = JSON.parse(raw) as unknown;
      return parsed && typeof parsed === 'object' ? (parsed as Record<string, unknown>) : {};
    } catch {
      return {};
    }
  }
  return raw;
}

/** What the model sees from a lookup: entities (with graph ids when added), links, messages, extra data — size-capped. */
export function summarizeTransform(res: TransformResponse, added?: IngestResult, inputId?: string): unknown {
  const byRef = new Map(res.entities.map((e) => [e.ref, e.value]));
  return {
    ...(added
      ? { added_to_graph: { input_entity_id: inputId, new_entities: added.created, updated_entities: added.merged, links: added.edges } }
      : { added_to_graph: false }),
    entities: res.entities.slice(0, 60).map((e) => ({
      ...(added?.ids[e.ref] ? { id: added.ids[e.ref] } : {}),
      type: e.type,
      value: e.value,
      properties: e.properties ?? {},
    })),
    entity_count: res.entities.length,
    links: (res.edges ?? []).slice(0, 60).map((e) => `${byRef.get(e.source) ?? 'input'} —${e.label}→ ${byRef.get(e.target) ?? 'input'}`),
    messages: (res.messages ?? []).map((m) => `${m.level}: ${m.text}`),
    data: res.data ?? {},
  };
}

function clipJson(value: unknown, max = MAX_TOOL_RESULT_CHARS): string {
  const s = JSON.stringify(value);
  return s.length > max ? `${s.slice(0, max)}… [truncated ${s.length - max} chars]` : s;
}
