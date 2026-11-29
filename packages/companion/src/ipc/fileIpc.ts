import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import type {
  CompanionIpcInboxFile,
  CompanionNoticeMessage,
  CompanionStatusMessage,
  CompanionSvcClientPayloadMessage,
  ModIpcOutboxFile,
  ModToCompanionMessage,
} from '@hzn-voice/protocol-common';
import { IPC_VERSION } from '@hzn-voice/protocol-common';

export function resolveDefaultHorizonDirs(): string[] {
  const dirs: string[] = [];
  if (process.env['HORIZON_GAME_DIR']) {
    dirs.push(process.env['HORIZON_GAME_DIR']);
  }
  const home = os.homedir();
  if (process.platform === 'win32') {
    const appData = process.env['APPDATA'] ?? path.join(home, 'AppData', 'Roaming');
    dirs.push(path.join(appData, 'horizon'));
    dirs.push(path.join(appData, '.horizon'));
  } else if (process.platform === 'darwin') {
    dirs.push(path.join(home, 'Library', 'Application Support', 'horizon'));
  } else {
    const xdgData = process.env['XDG_DATA_HOME'] ?? path.join(home, '.local', 'share');
    dirs.push(path.join(xdgData, 'horizon'));
    dirs.push(path.join(home, '.horizon'));
  }
  return [...new Set(dirs)];
}

export function resolveIpcFolder(horizonGameDir?: string): string {
  const candidates = horizonGameDir ? [horizonGameDir] : resolveDefaultHorizonDirs();
  const chosenBase =
    candidates.find((d) => fs.existsSync(d)) ?? candidates[0] ?? path.join(os.homedir(), '.horizon');
  return path.join(chosenBase, 'horizon-mod-data', 'hzn_voice', 'ipc');
}

/**
 * Atomic JSON file IPC transport backed by Horizon's `Host::data_files()` directory
 * (`<game_dir>/horizon-mod-data/hzn_voice/ipc/`). Used seamlessly on online-mode servers
 * where the proxy operates in raw passthrough mode.
 */
export class FileIpcBridge {
  private readonly ipcDir: string;
  private readonly outboxPath: string;
  private readonly inboxPath: string;
  private pollTimer: NodeJS.Timeout | null = null;
  private lastSeenSeq = 0;
  private lastOutboxUpdatedAtMs = 0;
  private pendingOutgoingPayloads: Array<{
    msg: CompanionSvcClientPayloadMessage;
    queuedAtMs: number;
  }> = [];
  private pendingNotices: Array<{ msg: CompanionNoticeMessage; queuedAtMs: number }> = [];
  private nextOutSeq = 1;

  constructor(
    horizonGameDir: string | undefined,
    private readonly onMessages: (messages: ModToCompanionMessage[]) => void,
  ) {
    this.ipcDir = resolveIpcFolder(horizonGameDir);
    this.outboxPath = path.join(this.ipcDir, 'mod_to_companion.json');
    this.inboxPath = path.join(this.ipcDir, 'companion_to_mod.json');
  }

  getIpcDirectory(): string {
    return this.ipcDir;
  }

  start(pollIntervalMs = 50): void {
    if (this.pollTimer) {
      return;
    }
    fs.mkdirSync(this.ipcDir, { recursive: true });
    this.pollTimer = setInterval(() => this.pollOnce(), pollIntervalMs);
    this.pollTimer.unref();
  }

  stop(): void {
    if (this.pollTimer) {
      clearInterval(this.pollTimer);
      this.pollTimer = null;
    }
  }

  pollOnce(): void {
    if (!fs.existsSync(this.outboxPath)) {
      return;
    }
    try {
      const raw = fs.readFileSync(this.outboxPath, 'utf8');
      const parsed = JSON.parse(raw) as ModIpcOutboxFile;
      if (!parsed || !Array.isArray(parsed.messages)) {
        return;
      }
      if (parsed.messages.length > 0) {
        let maxSeq = 0;
        for (const m of parsed.messages) {
          if (typeof m.seq === 'number' && m.seq > maxSeq) {
            maxSeq = m.seq;
          }
        }
        if (
          maxSeq > 0 &&
          maxSeq < this.lastSeenSeq &&
          typeof parsed.updatedAtMs === 'number' &&
          parsed.updatedAtMs !== this.lastOutboxUpdatedAtMs
        ) {
          this.lastSeenSeq = 0;
        }
      }
      const fresh = parsed.messages.filter((m) => typeof m.seq === 'number' && m.seq > this.lastSeenSeq);
      if (fresh.length > 0) {
        this.lastSeenSeq = fresh[fresh.length - 1]!.seq;
        if (typeof parsed.updatedAtMs === 'number') {
          this.lastOutboxUpdatedAtMs = parsed.updatedAtMs;
        }
        this.onMessages(fresh);
      }
    } catch {
      // Ignore transient partial/locked read; atomic write on mod side minimizes this.
    }
  }

  queueOutgoingPayload(channel: string, data: Buffer): void {
    this.pendingOutgoingPayloads.push({
      msg: {
        type: 'svc_client_payload',
        v: IPC_VERSION,
        seq: this.nextOutSeq++,
        channel,
        dataBase64: data.toString('base64'),
      },
      queuedAtMs: Date.now(),
    });
    while (this.pendingOutgoingPayloads.length > 16) {
      this.pendingOutgoingPayloads.shift();
    }
  }

  queueNotice(level: 'info' | 'warn' | 'error', text: string): void {
    this.pendingNotices.push({
      msg: {
        type: 'notice',
        v: IPC_VERSION,
        seq: this.nextOutSeq++,
        level,
        text,
      },
      queuedAtMs: Date.now(),
    });
    while (this.pendingNotices.length > 8) {
      this.pendingNotices.shift();
    }
  }

  writeInboxSnapshot(status: CompanionStatusMessage): void {
    fs.mkdirSync(this.ipcDir, { recursive: true });
    const now = Date.now();
    const cutoff = now - 10_000;
    this.pendingOutgoingPayloads = this.pendingOutgoingPayloads.filter(
      (entry) => entry.queuedAtMs >= cutoff,
    );
    this.pendingNotices = this.pendingNotices.filter((entry) => entry.queuedAtMs >= cutoff);
    const inbox: CompanionIpcInboxFile = {
      v: IPC_VERSION,
      updatedAtMs: now,
      status: { ...status, seq: this.nextOutSeq++ },
      outgoingPayloads: this.pendingOutgoingPayloads.map((entry) => entry.msg),
      notices: this.pendingNotices.map((entry) => entry.msg),
    };
    const tmp = `${this.inboxPath}.tmp.${process.pid}`;
    fs.writeFileSync(tmp, JSON.stringify(inbox), 'utf8');
    fs.renameSync(tmp, this.inboxPath);
  }
}
