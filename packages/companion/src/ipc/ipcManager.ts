import { EventEmitter } from 'node:events';
import {
  IPC_VERSION,
  type ActivationModeKind,
  type CompanionNoticeMessage,
  type CompanionStatusMessage,
  type ModGroupActionMessage,
  type ModHelloMessage,
  type ModToCompanionMessage,
} from '@hzn-voice/protocol-common';
import { HZN_IPC_CHANNEL, type McProxy } from '../proxy/mcProxy.js';
import { FileIpcBridge } from './fileIpc.js';

export interface IpcManagerEvents {
  hello: [msg: ModHelloMessage];
  control: [
    msg: {
      pttActive: boolean;
      whispering: boolean;
      muted: boolean;
      deafened: boolean;
      disabled: boolean;
      micTest: boolean;
      activationMode?: ActivationModeKind;
    },
  ];
  spatial: [
    msg: {
      listener: { x: number; y: number; z: number; yawDeg: number };
      dimension: string;
      players: Array<{ uuid: string; entityId: number; name: string; x: number; y: number; z: number }>;
    },
  ];
  svcServerPayload: [channel: string, data: Buffer];
  groupAction: [msg: ModGroupActionMessage];
  disconnect: [];
}

/**
 * Unified IPC manager combining In-Band Proxy CustomPayload (`hzn_voice:ipc`)
 * and `FileIpcBridge` (`horizon-mod-data/hzn_voice/ipc/`).
 */
export class IpcManager extends EventEmitter<IpcManagerEvents> {
  private readonly fileBridge: FileIpcBridge;
  private proxyInBandActive = false;
  private outSeq = 1;

  constructor(
    private readonly proxy: McProxy | null,
    horizonGameDir?: string,
  ) {
    super();
    this.fileBridge = new FileIpcBridge(horizonGameDir, (msgs) => {
      for (const m of msgs) {
        this.dispatchModMessage(m);
      }
    });

    if (this.proxy) {
      this.proxy.on('ipcPayload', (data) => {
        try {
          const parsed = JSON.parse(data.toString('utf8')) as ModToCompanionMessage;
          this.proxyInBandActive = true;
          this.dispatchModMessage(parsed);
        } catch {
          // Ignore malformed IPC JSON
        }
      });
      this.proxy.on('onlineModePassthrough', () => {
        this.proxyInBandActive = false;
      });
      this.proxy.on('clientDisconnected', () => {
        this.proxyInBandActive = false;
      });
    }
  }

  start(pollIntervalMs = 50): void {
    this.fileBridge.start(pollIntervalMs);
  }

  stop(): void {
    this.fileBridge.stop();
  }

  getFileIpcDir(): string {
    return this.fileBridge.getIpcDirectory();
  }

  getFileOutboxPath(): string {
    return this.fileBridge.getOutboxPath();
  }

  isProxyInBandActive(): boolean {
    return this.proxyInBandActive && Boolean(this.proxy?.isInPlayUnencrypted());
  }

  sendStatus(status: Omit<CompanionStatusMessage, 'type' | 'v' | 'seq'>): void {
    const msg: CompanionStatusMessage = {
      type: 'status',
      v: IPC_VERSION,
      seq: this.outSeq++,
      ...status,
    };

    if (this.isProxyInBandActive() && this.proxy) {
      this.proxy.sendClientboundCustomPayload(HZN_IPC_CHANNEL, Buffer.from(JSON.stringify(msg), 'utf8'));
      return;
    }
    this.fileBridge.writeInboxSnapshot(msg);
  }

  sendSvcClientPayload(channel: string, data: Buffer): boolean {
    if (this.proxy?.isInPlayUnencrypted()) {
      return this.proxy.sendServerboundCustomPayload(channel, data);
    }
    // Online-mode / direct connection fallback: queue payload for HMod to submit via ClientHost::send_packet.
    this.fileBridge.queueOutgoingPayload(channel, data);
    return true;
  }

  sendNotice(level: CompanionNoticeMessage['level'], text: string): void {
    const notice: CompanionNoticeMessage = {
      type: 'notice',
      v: IPC_VERSION,
      seq: this.outSeq++,
      level,
      text,
    };
    if (this.isProxyInBandActive() && this.proxy) {
      this.proxy.sendClientboundCustomPayload(
        HZN_IPC_CHANNEL,
        Buffer.from(JSON.stringify(notice), 'utf8'),
      );
    }
    this.fileBridge.queueNotice(level, text);
  }

  private dispatchModMessage(msg: ModToCompanionMessage): void {
    switch (msg.type) {
      case 'hello':
        this.emit('hello', msg);
        break;
      case 'control':
        this.emit('control', msg);
        break;
      case 'spatial':
        this.emit('spatial', msg);
        break;
      case 'svc_server_payload':
        this.emit('svcServerPayload', msg.channel, Buffer.from(msg.dataBase64, 'base64'));
        break;
      case 'group_action':
        this.emit('groupAction', msg);
        break;
      case 'disconnect':
        this.emit('disconnect');
        break;
    }
  }
}
