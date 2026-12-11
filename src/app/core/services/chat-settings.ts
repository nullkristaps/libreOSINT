import { Injectable, effect, signal } from '@angular/core';

const KEY = 'libre-osint.ai-settings';
export const DEFAULT_OLLAMA_URL = 'http://localhost:11434';

/** quick: a few lookups. thorough: more steps, and the app sends the AI back for unchecked leads. */
export type InvestigationDepth = 'quick' | 'thorough';

/**
 * ollama: a local Ollama server.
 * claude-code: the user's own Claude Code CLI, signed in with their Claude account (uses their subscription).
 */
export type AiProvider = 'ollama' | 'claude-code';

/** Model aliases Claude Code understands; '' keeps the user's Claude Code default. */
export const CLAUDE_MODELS: { value: string; label: string }[] = [
  { value: '', label: 'Claude Code default' },
  { value: 'opus', label: 'Opus' },
  { value: 'sonnet', label: 'Sonnet' },
  { value: 'haiku', label: 'Haiku' },
];

interface Stored {
  provider: AiProvider;
  url: string;
  model: string;
  claudePath: string;
  claudeModel: string;
  autoApply: boolean;
  depth: InvestigationDepth;
}

/** AI investigator preferences (per machine, not per case). */
@Injectable({ providedIn: 'root' })
export class ChatSettings {
  readonly provider = signal<AiProvider>('ollama');
  readonly url = signal(DEFAULT_OLLAMA_URL);
  /** Ollama model. */
  readonly model = signal('');
  /** Path to the `claude` binary; '' = find it automatically. */
  readonly claudePath = signal('');
  readonly claudeModel = signal('');
  /** When off, graph changes proposed by the AI are shown as cards for review instead of applied. */
  readonly autoApply = signal(true);
  readonly depth = signal<InvestigationDepth>('thorough');

  constructor() {
    try {
      const s = JSON.parse(localStorage.getItem(KEY) ?? '{}') as Partial<Stored>;
      if (s.provider === 'ollama' || s.provider === 'claude-code') this.provider.set(s.provider);
      if (typeof s.url === 'string' && s.url) this.url.set(s.url);
      if (typeof s.model === 'string') this.model.set(s.model);
      if (typeof s.claudePath === 'string') this.claudePath.set(s.claudePath);
      if (typeof s.claudeModel === 'string') this.claudeModel.set(s.claudeModel);
      if (typeof s.autoApply === 'boolean') this.autoApply.set(s.autoApply);
      if (s.depth === 'quick' || s.depth === 'thorough') this.depth.set(s.depth);
    } catch {
      /* corrupt settings: keep defaults */
    }
    effect(() => {
      const s: Stored = {
        provider: this.provider(),
        url: this.url(),
        model: this.model(),
        claudePath: this.claudePath(),
        claudeModel: this.claudeModel(),
        autoApply: this.autoApply(),
        depth: this.depth(),
      };
      localStorage.setItem(KEY, JSON.stringify(s));
    });
  }

  /** What the reply header shows as the model. */
  modelLabel(): string {
    if (this.provider() === 'claude-code') {
      const m = CLAUDE_MODELS.find((x) => x.value === this.claudeModel());
      return `Claude Code · ${m && m.value ? m.label : this.claudeModel() || 'default'}`;
    }
    return this.model();
  }
}
