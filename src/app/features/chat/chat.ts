import { MAX_TOOL_STEPS, MAX_TOOL_STEPS_THOROUGH } from '../../core/models/chat-context';
import {
  ChangeDetectionStrategy,
  Component,
  ElementRef,
  OnInit,
  afterRenderEffect,
  computed,
  inject,
  signal,
  viewChild,
} from '@angular/core';
import { DomSanitizer, SafeHtml } from '@angular/platform-browser';
import { JsonPipe } from '@angular/common';
import { ChatService } from '../../core/services/chat';
import { AiProvider, CLAUDE_MODELS, ChatSettings } from '../../core/services/chat-settings';
import { GraphStore } from '../../core/services/graph-store';
import { ClaudeCodeStatus, TauriBridge } from '../../core/services/tauri-bridge';
import { renderMarkdown } from '../../core/models/markdown';
import { ENTITY_META } from '../../core/models/entity-meta';
import { ChatMessage, Proposal } from '../../core/models/chat';
import { EntityType, isEntityType } from '../../core/models/entity';

@Component({
  selector: 'app-chat',
  changeDetection: ChangeDetectionStrategy.OnPush,
  imports: [JsonPipe],
  templateUrl: './chat.html',
  styleUrl: './chat.css',
  host: { class: 'chat' },
})
export class Chat implements OnInit {
  protected readonly chat = inject(ChatService);
  protected readonly settings = inject(ChatSettings);
  protected readonly store = inject(GraphStore);
  private readonly bridge = inject(TauriBridge);
  private readonly sanitizer = inject(DomSanitizer);
  private readonly logEl = viewChild<ElementRef<HTMLElement>>('log');

  protected readonly settingsOpen = signal(false);
  protected readonly quickSteps = MAX_TOOL_STEPS;
  protected readonly thoroughSteps = MAX_TOOL_STEPS_THOROUGH;
  protected readonly models = signal<string[]>([]);
  protected readonly modelStatus = signal<'unknown' | 'loading' | 'ok' | 'error'>('unknown');
  protected readonly modelError = signal('');
  protected readonly claudeModels = CLAUDE_MODELS;
  protected readonly claude = signal<ClaudeCodeStatus | null>(null);
  protected readonly claudeState = signal<'unknown' | 'loading' | 'ok' | 'error'>('unknown');
  protected readonly claudeError = signal('');
  /** Status dot for whichever provider is in use. */
  protected readonly status = computed(() => (this.settings.provider() === 'claude-code' ? this.claudeState() : this.modelStatus()));
  protected readonly statusTitle = computed(() =>
    this.settings.provider() === 'claude-code'
      ? this.claudeError() || (this.claude() ? `Claude Code ${this.claude()!.version}` : 'Claude Code')
      : this.modelError() || 'Ollama ' + this.modelStatus(),
  );
  protected readonly ready = computed(() => this.settings.provider() === 'claude-code' || !!this.settings.model());
  protected readonly meta = ENTITY_META;
  protected readonly selectedCount = computed(() => this.store.selectedIds().length);
  protected readonly suggestions = [
    'Investigate the selected entity and add what you find to the graph.',
    'Find subdomains and hosting for the selected domain.',
    'Who owns the selected IP address?',
    'Summarize this investigation so far.',
  ];
  private readonly htmlCache = new Map<string, SafeHtml>();

  constructor() {
    // Keep the newest message in view.
    afterRenderEffect(() => {
      this.chat.messages();
      const el = this.logEl()?.nativeElement;
      if (el) el.scrollTop = el.scrollHeight;
    });
  }

  ngOnInit(): void {
    void this.refresh();
  }

  protected setProvider(value: string): void {
    this.settings.provider.set(value as AiProvider);
    void this.refresh();
  }

  private refresh(): Promise<void> {
    return this.settings.provider() === 'claude-code' ? this.refreshClaude() : this.refreshModels();
  }

  async refreshClaude(): Promise<void> {
    if (!this.bridge.isTauri) {
      this.claude.set(null);
      this.claudeState.set('error');
      this.claudeError.set('Claude Code needs the desktop app (npm run tauri dev).');
      return;
    }
    this.claudeState.set('loading');
    try {
      const s = await this.bridge.claudeCodeStatus(this.settings.claudePath());
      this.claude.set(s);
      if (s.logged_in === false) {
        this.claudeState.set('error');
        this.claudeError.set('Claude Code is not signed in. Run `claude auth login` in a terminal, then press ↻.');
      } else {
        this.claudeState.set('ok');
        this.claudeError.set('');
      }
    } catch (err) {
      this.claude.set(null);
      this.claudeState.set('error');
      this.claudeError.set((err as Error).message);
    }
  }

  protected setClaudePath(value: string): void {
    this.settings.claudePath.set(value.trim());
    void this.refreshClaude();
  }

  async refreshModels(): Promise<void> {
    this.modelStatus.set('loading');
    try {
      const names = await this.bridge.ollamaModels(this.settings.url());
      this.models.set(names);
      this.modelStatus.set('ok');
      this.modelError.set(names.length ? '' : 'Ollama is running but has no models. Pull one, e.g. `ollama pull qwen3`.');
      if (names.length && !names.includes(this.settings.model())) this.settings.model.set(names[0]);
    } catch (err) {
      this.models.set([]);
      this.modelStatus.set('error');
      this.modelError.set((err as Error).message);
    }
  }

  protected setUrl(value: string): void {
    this.settings.url.set(value.trim() || 'http://localhost:11434');
    void this.refreshModels();
  }

  protected send(ev?: Event): void {
    ev?.preventDefault();
    const text = this.chat.draft();
    if (!text.trim() || this.chat.busy()) return;
    this.chat.draft.set('');
    void this.chat.send(text);
  }

  protected onKey(ev: KeyboardEvent): void {
    if (ev.key === 'Enter' && !ev.shiftKey && !ev.isComposing) this.send(ev);
  }

  protected md(text: string): SafeHtml {
    let html = this.htmlCache.get(text);
    if (!html) {
      // renderMarkdown escapes all input; only its own whitelisted tags are emitted.
      html = this.sanitizer.bypassSecurityTrustHtml(renderMarkdown(text));
      if (this.htmlCache.size > 500) this.htmlCache.clear();
      this.htmlCache.set(text, html);
    }
    return html;
  }

  /** Links in replies open in the system browser; the webview never navigates. */
  protected onContentClick(ev: MouseEvent): void {
    const a = (ev.target as HTMLElement).closest('a');
    if (!a) return;
    ev.preventDefault();
    void this.bridge.openExternal(a.getAttribute('href') ?? '');
  }

  protected labelOf(ref: string | undefined): string {
    return this.chat.labelOf(ref);
  }

  protected colorOf(type: string): string {
    return isEntityType(type) ? this.meta[type as EntityType].color : '#64748b';
  }

  protected pendingIn(m: ChatMessage): number {
    return m.meta?.proposals.filter((p) => p.status === 'pending' || p.status === 'error').length ?? 0;
  }

  protected propsOf(p: Proposal): [string, string][] {
    if (p.kind !== 'entity') return [];
    return Object.entries(p.args.properties ?? {})
      .slice(0, 6)
      .map(([k, v]) => [k, typeof v === 'string' ? v : JSON.stringify(v)]);
  }

  protected useSuggestion(text: string): void {
    this.chat.draft.set(text);
  }
}
