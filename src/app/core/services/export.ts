import { Injectable, computed, inject, signal } from '@angular/core';
import { CanvasControl } from './canvas-control';
import { ConsoleLog } from './console-log';
import { GraphStore } from './graph-store';
import { ExportFormat, TauriBridge } from './tauri-bridge';

export type ExportKind = ExportFormat | 'png';

const KINDS: Record<ExportKind, { label: string; filter: string; extension: string; mime: string }> = {
  markdown: { label: 'report', filter: 'Markdown report', extension: 'md', mime: 'text/markdown' },
  graphml: { label: 'GraphML', filter: 'GraphML', extension: 'graphml', mime: 'application/graphml+xml' },
  csv: { label: 'CSV', filter: 'CSV', extension: 'csv', mime: 'text/csv' },
  json: { label: 'JSON', filter: 'JSON', extension: 'json', mime: 'application/json' },
  png: { label: 'image', filter: 'PNG image', extension: 'png', mime: 'image/png' },
};

/**
 * File ▸ Export. Desktop: native save dialog, files written by Rust (`src-tauri/src/export`).
 * Browser preview: JSON and PNG download; the other formats need the desktop app.
 * Exports are for sharing results, so they never include the AI conversation.
 */
@Injectable({ providedIn: 'root' })
export class ExportService {
  private readonly bridge = inject(TauriBridge);
  private readonly store = inject(GraphStore);
  private readonly canvas = inject(CanvasControl);
  private readonly log = inject(ConsoleLog);

  readonly busy = signal(false);
  readonly canExport = computed(() => this.store.counts().entities > 0 && !this.busy());

  async export(kind: ExportKind): Promise<void> {
    if (this.busy()) return;
    const k = KINDS[kind];
    this.busy.set(true);
    try {
      const name = slug(this.store.caseName());
      const png = kind === 'png' ? this.canvas.pngProvider?.() : undefined;
      if (kind === 'png' && !png) throw new Error('there is no graph to draw');

      if (!this.bridge.isTauri) {
        if (kind === 'png') return download(`${name}.png`, base64Blob(png!, k.mime));
        if (kind === 'json')
          return download(
            `${name}.json`,
            new Blob([JSON.stringify(this.store.snapshot(), null, 2)], {
              type: k.mime,
            }),
          );
        this.log.log('warn', 'export', `Exporting ${k.label} needs the desktop app`);
        return;
      }

      const path = await this.bridge.pickExportPath(name, k.filter, k.extension);
      if (!path) return;
      if (kind === 'png') {
        await this.bridge.exportPng(path, png!);
        this.log.log('info', 'export', `Saved image ${path}`);
      } else {
        const files = await this.bridge.exportCase(path, kind, this.store.snapshot());
        this.log.log('info', 'export', `Exported ${k.label}: ${files.join(', ')}`);
      }
    } catch (err) {
      this.log.log('error', 'export', `Could not export ${k.label}: ${err instanceof Error ? err.message : String(err)}`);
    } finally {
      this.busy.set(false);
    }
  }
}

function slug(name: string): string {
  return (
    name
      .trim()
      .replace(/[^\w.-]+/g, '-')
      .replace(/^-+|-+$/g, '') || 'investigation'
  );
}

function base64Blob(b64: string, type: string): Blob {
  const bin = atob(b64);
  const bytes = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
  return new Blob([bytes], { type });
}

function download(filename: string, blob: Blob): void {
  const url = URL.createObjectURL(blob);
  const a = Object.assign(document.createElement('a'), {
    href: url,
    download: filename,
  });
  a.click();
  setTimeout(() => URL.revokeObjectURL(url), 0);
}
