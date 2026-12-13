import { ChangeDetectionStrategy, Component, ElementRef, afterNextRender, inject, signal, viewChild } from '@angular/core';
import { UiState } from '../../core/services/ui-state';
import { NetworkMode, NetworkSettings } from '../../core/services/network-settings';
import { BridgeError, KeyStatus, TauriBridge, TransformFolders } from '../../core/services/tauri-bridge';
import { TransformService } from '../../core/services/transform-service';

interface CheckResult {
  ok: boolean;
  text: string;
}

@Component({
  selector: 'app-settings',
  changeDetection: ChangeDetectionStrategy.OnPush,
  template: `
    <div class="modal-backdrop" (click)="close()"></div>
    <div class="modal settings" role="dialog" aria-modal="true" aria-labelledby="settings-title" (keydown.escape)="close()">
      <h2 id="settings-title">Settings</h2>

      <section>
        <h3>Network for lookups</h3>
        <p class="muted small">
          Lookups contact third-party services and sometimes the target itself. Route them through a proxy so they don't come from your own
          IP address.
        </p>
        <div class="radio-list" role="radiogroup" aria-label="Network for lookups">
          @for (o of options; track o.mode) {
            <label class="radio">
              <input type="radio" name="net-mode" [value]="o.mode" [checked]="network.mode() === o.mode" (change)="setMode(o.mode)" />
              <span>
                <strong>{{ o.label }}</strong>
                <span class="muted small">{{ o.hint }}</span>
              </span>
            </label>
          }
        </div>
        @if (network.mode() === 'custom') {
          <input
            #custom
            class="mono custom-proxy"
            placeholder="socks5h://127.0.0.1:1080  or  http://proxy:8080"
            aria-label="Proxy URL"
            [value]="network.customUrl()"
            (input)="network.customUrl.set(custom.value.trim()); result.set(null)"
          />
        }
        <div class="check-row">
          <button type="button" [disabled]="checking() || !bridge.isTauri || network.missingUrl()" (click)="check()">
            {{ checking() ? 'Checking…' : 'Test connection' }}
          </button>
          @if (!bridge.isTauri) {
            <span class="muted small">Available in the desktop app.</span>
          } @else if (network.missingUrl()) {
            <span class="small bad">Enter a proxy URL. Lookups are blocked until you do.</span>
          } @else if (result(); as r) {
            <span class="small" [class.ok]="r.ok" [class.bad]="!r.ok">{{ r.text }}</span>
          }
        </div>
        <label class="setting-toggle">
          <input type="checkbox" [checked]="network.allowPrivate()" (change)="network.allowPrivate.set($any($event.target).checked)" />
          <span>Let lookups I run reach local and private addresses</span>
        </label>
        <p class="muted small">
          Off: lookups refuse localhost, 192.168.x.x and other private addresses, so a web page cannot use them to probe your network. The
          AI investigator's lookups are always refused.
        </p>
        <ul class="muted small settings-notes">
          <li>If the proxy is unreachable, lookups fail rather than falling back to a direct connection.</li>
          <li>Hostnames are resolved through the proxy (no DNS leaks); DNS lookups switch to DNS-over-HTTPS.</li>
          <li>The AI chat's connection to your local Ollama is not proxied.</li>
          <li>Claude Code connects to Anthropic itself and does not use this proxy (it follows its own HTTPS_PROXY setting).</li>
          <li>Credentials in a custom proxy URL are stored in this app's settings on this computer.</li>
        </ul>
      </section>

      <section>
        <h3>API keys</h3>
        <p class="muted small">
          Some lookups need a key from the service they query. Keys are kept in your system keychain, never in case files or exports, and
          each lookup only receives the keys it asks for.
        </p>
        @if (!bridge.isTauri) {
          <p class="muted small">Available in the desktop app.</p>
        } @else if (keys().length === 0) {
          <p class="muted small">None of your lookups uses an API key.</p>
        } @else {
          <ul class="key-list">
            @for (k of keys(); track k.name) {
              <li class="key-row">
                <div class="key-head">
                  <span class="mono">{{ k.name }}</span>
                  <span class="small" [class.ok]="k.set" [class.bad]="!k.set && k.required" [class.muted]="!k.set && !k.required">{{
                    k.set ? 'Stored' : k.required ? 'Not set' : 'Optional'
                  }}</span>
                </div>
                <div class="muted small">Used by {{ k.used_by.join(', ') }}</div>
                <div class="key-edit">
                  <input
                    #kv
                    type="password"
                    class="mono"
                    autocomplete="off"
                    spellcheck="false"
                    [placeholder]="k.set ? 'Paste a new key to replace it' : 'Paste key'"
                    [attr.aria-label]="'API key ' + k.name"
                    (keydown.enter)="saveKey(k.name, kv)"
                  />
                  <button type="button" [disabled]="keyBusy()" (click)="saveKey(k.name, kv)">Save</button>
                  @if (k.set) {
                    <button type="button" [disabled]="keyBusy()" (click)="removeKey(k.name)">Remove</button>
                  }
                </div>
              </li>
            }
          </ul>
        }
        @if (keyMsg(); as m) {
          <p class="small" [class.ok]="m.ok" [class.bad]="!m.ok">{{ m.text }}</p>
        }
      </section>

      <section>
        <h3>Your transforms</h3>
        <p class="muted small">
          Add your own lookups: put a script and a <span class="mono">manifest.json</span> entry in your transforms folder, then reload.
          They follow the same JSON contract as the built-in ones and can import <span class="mono">osint_transform</span>.
        </p>
        @if (!bridge.isTauri) {
          <p class="muted small">Available in the desktop app.</p>
        } @else {
          @if (folders(); as f) {
            @if (f.user_dir) {
              <p class="small mono folder-path">{{ f.user_dir }}</p>
            }
            <p class="small">{{ f.builtin_count }} built-in · {{ f.user_count }} of yours</p>
            @if (f.error) {
              <p class="small bad">{{ f.error }}</p>
            }
            @for (w of f.warnings; track w) {
              <p class="small bad">{{ w }}</p>
            }
          }
          <div class="check-row">
            <button type="button" [disabled]="folderBusy()" (click)="openFolder()">Open folder</button>
            <button type="button" [disabled]="folderBusy()" (click)="reload()">Reload</button>
          </div>
        }
      </section>

      <div class="modal-actions">
        <button #closeBtn type="button" class="primary" (click)="close()">Done</button>
      </div>
    </div>
  `,
})
export class Settings {
  protected readonly ui = inject(UiState);
  protected readonly network = inject(NetworkSettings);
  protected readonly bridge = inject(TauriBridge);
  protected readonly checking = signal(false);
  protected readonly result = signal<CheckResult | null>(null);
  private readonly transforms = inject(TransformService);
  protected readonly keys = signal<KeyStatus[]>([]);
  protected readonly keyBusy = signal(false);
  protected readonly keyMsg = signal<CheckResult | null>(null);
  protected readonly folders = signal<TransformFolders | null>(null);
  protected readonly folderBusy = signal(false);
  private readonly closeBtn = viewChild<ElementRef<HTMLButtonElement>>('closeBtn');

  protected readonly options: { mode: NetworkMode; label: string; hint: string }[] = [
    { mode: 'direct', label: 'Direct', hint: 'Lookups come from your own IP address.' },
    { mode: 'custom', label: 'Proxy', hint: 'SOCKS5 or HTTP(S) proxy URL.' },
  ];

  constructor() {
    afterNextRender(() => this.closeBtn()?.nativeElement.focus());
    void this.refreshKeys();
    void this.bridge
      .transformFolders()
      .then((f) => this.folders.set(f))
      .catch(() => undefined);
  }

  private async refreshKeys(): Promise<void> {
    try {
      this.keys.set(await this.bridge.vaultStatus());
    } catch (err) {
      this.keyMsg.set({ ok: false, text: (err as BridgeError).message });
    }
  }

  protected async saveKey(name: string, input: HTMLInputElement): Promise<void> {
    if (!input.value.trim()) return;
    await this.keyAction(async () => {
      await this.bridge.vaultSet(name, input.value);
      input.value = '';
      return `${name} saved to the keychain`;
    });
  }

  protected async removeKey(name: string): Promise<void> {
    const ok = await this.bridge.confirm(
      `Remove the API key ${name} from the keychain? Lookups that need it stop working until you add it again.`,
    );
    if (!ok) return;
    await this.keyAction(async () => {
      await this.bridge.vaultDelete(name);
      return `${name} removed`;
    });
  }

  private async keyAction(fn: () => Promise<string>): Promise<void> {
    this.keyBusy.set(true);
    this.keyMsg.set(null);
    try {
      this.keyMsg.set({ ok: true, text: await fn() });
      await this.refreshKeys();
    } catch (err) {
      this.keyMsg.set({ ok: false, text: (err as BridgeError).message });
    } finally {
      this.keyBusy.set(false);
    }
  }

  protected async openFolder(): Promise<void> {
    await this.folderAction(async () => {
      await this.bridge.transformOpenFolder();
      this.folders.set(await this.bridge.transformFolders());
    });
  }

  protected async reload(): Promise<void> {
    await this.folderAction(async () => {
      await this.transforms.reload();
      this.folders.set(await this.bridge.transformFolders());
      await this.refreshKeys();
    });
  }

  private async folderAction(fn: () => Promise<void>): Promise<void> {
    this.folderBusy.set(true);
    try {
      await fn();
    } catch (err) {
      const f = this.folders();
      const text = (err as BridgeError).message;
      this.folders.set(f ? { ...f, warnings: [...f.warnings, text] } : null);
    } finally {
      this.folderBusy.set(false);
    }
  }

  protected setMode(mode: NetworkMode): void {
    this.network.mode.set(mode);
    this.result.set(null);
  }

  async check(): Promise<void> {
    if (this.network.missingUrl()) return; // never test (or connect) directly while proxy mode is on
    this.checking.set(true);
    this.result.set(null);
    try {
      const r = await this.bridge.networkCheck(this.network.proxy());
      this.result.set({
        ok: this.network.mode() === 'direct' || r.proxied,
        text: `Lookups exit from ${r.ip}`,
      });
    } catch (err) {
      this.result.set({ ok: false, text: (err as BridgeError).message });
    } finally {
      this.checking.set(false);
    }
  }

  protected close(): void {
    this.ui.settingsOpen.set(false);
  }
}
