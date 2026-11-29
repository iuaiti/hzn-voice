import dgram from 'node:dgram';
import {
  VoiceAdapter,
  type GroupType,
  type Vec3,
  type VoiceAdapterStateSnapshot,
  type VoiceGroupView,
  type VoicePlayerView,
} from '@hzn-voice/protocol-common';
import type { SvcCipherMode } from './crypto.js';
import {
  decodeAddGroupPacket,
  decodeJoinedGroupPacket,
  decodePlayerStatePacket,
  decodePlayerStatesPacket,
  decodeRemoveGroupPacket,
  decodeRemovePlayerStatePacket,
  decodeSecretPacket,
  encodeClientState,
  encodeCreateGroupPacket,
  encodeJoinGroupPacket,
  encodeRequestSecret,
  parseVoiceHost,
  type SvcSecretData,
} from './pluginPackets.js';
import {
  decodeServerUdpDatagram,
  encodeClientUdpDatagram,
  SvcUdpPacketId,
  type SvcUdpMessage,
} from './udpPackets.js';

export type SendPluginPayloadFn = (channel: string, data: Buffer) => void;

const SVC_CLIENT_CHANNELS = [
  'voicechat:secret',
  'voicechat:state',
  'voicechat:states',
  'voicechat:remove_state',
  'voicechat:add_group',
  'voicechat:remove_group',
  'voicechat:joined_group',
  'voicechat:add_category',
  'voicechat:remove_category',
];

export interface SvcAdapterOptions {
  mcServerHost: string;
  preferredCompatVersion?: 'auto' | 21 | 20 | 18;
  sendPluginPayload: SendPluginPayloadFn;
  reconnectDelayMs?: number;
}

export class SvcAdapter extends VoiceAdapter {
  readonly protocol = 'svc' as const;

  private mcServerHost: string;
  private compatVersion = 21;
  private cipherMode: SvcCipherMode = 'gcm';
  private secretRequested = false;
  private registeredClientChannels = false;
  private serverHintedCompat = false;
  private secretData: SvcSecretData | null = null;
  private voiceTarget: { host: string; port: number } | null = null;

  private socket: dgram.Socket | null = null;
  private probeTimer: NodeJS.Timeout | null = null;
  private authTimer: NodeJS.Timeout | null = null;
  private timeoutTimer: NodeJS.Timeout | null = null;
  private reconnectTimer: NodeJS.Timeout | null = null;

  private authenticated = false;
  private connected = false;
  private authNonce: Buffer | undefined;
  private lastKeepAliveMs = 0;

  private sequence = 0n;
  private stopPacketSent = true;
  private muted = false;
  private disabled = false;

  private readonly players = new Map<string, VoicePlayerView>();
  private readonly groups = new Map<string, VoiceGroupView>();
  private myGroupId: string | undefined;
  private lastError: string | undefined;

  constructor(private readonly options: SvcAdapterOptions) {
    super();
    this.mcServerHost = options.mcServerHost;
    if (options.preferredCompatVersion && options.preferredCompatVersion !== 'auto') {
      this.compatVersion = options.preferredCompatVersion;
      this.cipherMode = options.preferredCompatVersion <= 18 ? 'cbc' : 'gcm';
    }
  }

  setServerHost(host: string): void {
    const trimmed = host.trim();
    if (!trimmed || trimmed === '127.0.0.1' || trimmed === 'localhost' || trimmed === '::1') {
      return;
    }
    this.mcServerHost = trimmed;
    this.emitState();
  }

  isConnected(): boolean {
    return this.authenticated && this.connected;
  }

  getCompatibilityVersion(): number {
    return this.compatVersion;
  }

  getSnapshot(): VoiceAdapterStateSnapshot {
    return {
      connected: this.isConnected(),
      protocol: 'svc',
      compatVersion: this.compatVersion,
      serverHost: this.voiceTarget
        ? `${this.voiceTarget.host}:${this.voiceTarget.port}`
        : this.mcServerHost,
      selfUuid: this.secretData?.playerUuid,
      groupsEnabled: this.secretData?.groupsEnabled ?? false,
      voiceDistance: this.secretData?.voiceChatDistance ?? 48.0,
      players: [...this.players.values()],
      groups: [...this.groups.values()],
      myGroupId: this.myGroupId,
      lastError: this.lastError,
    };
  }

  /**
   * Called whenever `minecraft:register` announces server plugin channels.
   * Automatically distinguishes SVC v21 (`voicechat:client_state`) vs v20 (`voicechat:update_state`).
   */
  onServerRegisteredChannels(channels: string[]): void {
    const hasSvc = channels.some((c) => c.startsWith('voicechat:'));
    if (!hasSvc) {
      return;
    }

    this.serverHintedCompat = true;
    this.clearProbeTimer();

    if (!this.options.preferredCompatVersion || this.options.preferredCompatVersion === 'auto') {
      if (channels.includes('voicechat:client_state')) {
        this.compatVersion = 21;
        this.cipherMode = 'gcm';
      } else if (channels.includes('voicechat:update_state')) {
        this.compatVersion = 20;
        this.cipherMode = 'gcm';
      }
    }

    if (!this.secretRequested) {
      this.secretRequested = true;
      this.options.sendPluginPayload(
        'voicechat:request_secret',
        encodeRequestSecret(this.compatVersion),
      );
      this.emitState();
    }
  }

  /**
   * Starts proactive SVC secret requests when entering Play phase without requiring
   * `minecraft:register` in play phase (supports Paper/ViaVersion config-phase registration
   * and mid-session Companion launches) and falls back across compat versions 21 -> 20 -> 18.
   */
  startProactiveHandshake(initialDelayMs = 400, retryIntervalMs = 2000): void {
    if (this.secretData || this.secretRequested || this.probeTimer) {
      return;
    }

    const candidates: number[] =
      this.options.preferredCompatVersion && this.options.preferredCompatVersion !== 'auto'
        ? [this.options.preferredCompatVersion]
        : [21, 20, 18];

    const attemptProbe = (idx: number) => {
      this.probeTimer = null;
      if (this.secretData || idx >= candidates.length) {
        return;
      }
      if (!this.registeredClientChannels) {
        this.registeredClientChannels = true;
        this.options.sendPluginPayload(
          'minecraft:register',
          Buffer.from(SVC_CLIENT_CHANNELS.join('\0'), 'utf8'),
        );
      }
      if (idx === 0 && this.secretRequested) {
        return;
      }
      if (idx > 0 && this.serverHintedCompat) {
        return;
      }

      const ver = candidates[idx]!;
      this.requestSecret(ver);
      this.emit('notice', 'info', `Requesting SVC handshake (v${ver})`);
      this.emitState();

      if (idx + 1 < candidates.length && !this.secretData && !this.serverHintedCompat) {
        this.probeTimer = setTimeout(() => attemptProbe(idx + 1), retryIntervalMs);
        this.probeTimer.unref();
      }
    };

    this.probeTimer = setTimeout(() => attemptProbe(0), initialDelayMs);
    this.probeTimer.unref();
  }

  /**
   * Manually triggers `voicechat:request_secret` (e.g. if server did not send register in play phase).
   */
  requestSecret(forceCompatVersion?: number): void {
    if (forceCompatVersion !== undefined) {
      this.compatVersion = forceCompatVersion;
      this.cipherMode = forceCompatVersion <= 18 ? 'cbc' : 'gcm';
    }
    this.secretRequested = true;
    this.options.sendPluginPayload(
      'voicechat:request_secret',
      encodeRequestSecret(this.compatVersion),
    );
  }

  onServerPluginPayload(channel: string, data: Buffer): void {
    try {
      switch (channel) {
        case 'voicechat:secret': {
          this.clearProbeTimer();
          const parsed = decodeSecretPacket(data, this.compatVersion);
          this.secretData = parsed;
          this.voiceTarget = parseVoiceHost(
            parsed.voiceHost,
            this.mcServerHost,
            parsed.serverPort,
          );
          this.lastError = undefined;
          this.emit(
            'notice',
            'info',
            `SVC secret received, connecting UDP ${this.voiceTarget.host}:${this.voiceTarget.port}`,
          );
          this.syncOwnClientState();
          this.connectUdp();
          this.emitState();
          break;
        }
        case 'voicechat:state': {
          const st = decodePlayerStatePacket(data, this.compatVersion);
          this.players.set(st.uuid, {
            uuid: st.uuid,
            name: st.name,
            muted: st.muted || st.forceMuted,
            disabled: st.disabled || st.forceDisabled,
            disconnected: st.disconnected,
            groupId: st.groupId,
          });
          if (this.secretData && st.uuid === this.secretData.playerUuid) {
            this.myGroupId = st.groupId;
          }
          this.emitState();
          break;
        }
        case 'voicechat:states': {
          const list = decodePlayerStatesPacket(data, this.compatVersion);
          for (const st of list) {
            this.players.set(st.uuid, {
              uuid: st.uuid,
              name: st.name,
              muted: st.muted || st.forceMuted,
              disabled: st.disabled || st.forceDisabled,
              disconnected: st.disconnected,
              groupId: st.groupId,
            });
            if (this.secretData && st.uuid === this.secretData.playerUuid) {
              this.myGroupId = st.groupId;
            }
          }
          this.emitState();
          break;
        }
        case 'voicechat:remove_state': {
          const uuid = decodeRemovePlayerStatePacket(data);
          this.players.delete(uuid);
          this.emitState();
          break;
        }
        case 'voicechat:add_group': {
          const g = decodeAddGroupPacket(data);
          this.groups.set(g.id, {
            id: g.id,
            name: g.name,
            hasPassword: g.hasPassword,
            groupType: g.type,
          });
          this.emitState();
          break;
        }
        case 'voicechat:remove_group': {
          const id = decodeRemoveGroupPacket(data);
          this.groups.delete(id);
          if (this.myGroupId === id) {
            this.myGroupId = undefined;
          }
          this.emitState();
          break;
        }
        case 'voicechat:joined_group': {
          const joined = decodeJoinedGroupPacket(data);
          if (joined.wrongPassword) {
            this.emit('notice', 'warn', 'Wrong voice group password');
          } else {
            this.myGroupId = joined.groupId;
          }
          this.emitState();
          break;
        }
        default:
          break;
      }
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      this.lastError = `Failed parsing ${channel}: ${msg}`;
      this.emit('notice', 'error', this.lastError);
      this.emitState();
    }
  }

  sendMicFrame(opusData: Buffer, whispering: boolean): void {
    if (!this.isConnected() || !this.secretData) {
      return;
    }
    const seq = this.sequence++;
    this.stopPacketSent = false;
    this.sendUdp({
      id: SvcUdpPacketId.Mic,
      data: opusData,
      sequenceNumber: seq,
      whispering,
    });
  }

  sendStopTalking(): void {
    if (this.stopPacketSent || !this.isConnected()) {
      return;
    }
    const seq = this.sequence++;
    this.stopPacketSent = true;
    this.sendUdp({
      id: SvcUdpPacketId.Mic,
      data: Buffer.alloc(0),
      sequenceNumber: seq,
      whispering: false,
    });
  }

  setClientState(muted: boolean, disabled: boolean): void {
    const changed = this.muted !== muted || this.disabled !== disabled;
    this.muted = muted;
    this.disabled = disabled;
    if (changed && this.secretData) {
      this.syncOwnClientState();
    }
  }

  updatePosition(_pos: Vec3, _dimension: string): void {
    // SVC receives player coordinates directly from the Minecraft server.
  }

  createGroup(name: string, password: string | undefined, groupType: GroupType): void {
    if (!this.secretData?.groupsEnabled) {
      this.emit('notice', 'warn', 'Voice groups are disabled on this server');
      return;
    }
    this.options.sendPluginPayload(
      'voicechat:create_group',
      encodeCreateGroupPacket(name, password, groupType),
    );
  }

  joinGroup(groupId: string, password?: string): void {
    if (!this.secretData?.groupsEnabled) {
      return;
    }
    this.options.sendPluginPayload('voicechat:set_group', encodeJoinGroupPacket(groupId, password));
  }

  leaveGroup(): void {
    this.options.sendPluginPayload('voicechat:leave_group', Buffer.alloc(0));
    this.myGroupId = undefined;
    this.emitState();
  }

  disconnect(): void {
    this.clearTimers();
    this.closeSocket();
    const wasConnected = this.isConnected();
    this.authenticated = false;
    this.connected = false;
    this.authNonce = undefined;
    this.secretRequested = false;
    this.registeredClientChannels = false;
    this.serverHintedCompat = false;
    this.secretData = null;
    this.voiceTarget = null;
    this.players.clear();
    this.groups.clear();
    this.myGroupId = undefined;
    this.stopPacketSent = true;
    if (wasConnected) {
      this.emit('disconnected');
    }
    this.emitState();
  }

  private syncOwnClientState(): void {
    const payload = encodeClientState(this.compatVersion, this.muted, this.disabled);
    this.options.sendPluginPayload(payload.channel, payload.data);
  }

  private connectUdp(): void {
    this.clearTimers();
    this.closeSocket();
    if (!this.secretData || !this.voiceTarget) {
      return;
    }

    this.authenticated = false;
    this.connected = false;
    this.authNonce = undefined;

    const sock = dgram.createSocket('udp4');
    this.socket = sock;

    sock.on('message', (msg) => this.handleUdpPacket(msg));
    sock.on('error', (err) => {
      this.lastError = `SVC UDP error: ${err.message}`;
      this.emit('notice', 'error', this.lastError);
      this.handleUdpDrop('udp_error');
    });

    sock.bind(0, () => {
      this.sendAuthOrCheck();
      this.authTimer = setInterval(() => {
        if (this.authenticated && this.connected) {
          if (this.authTimer) {
            clearInterval(this.authTimer);
            this.authTimer = null;
          }
          return;
        }
        this.sendAuthOrCheck();
      }, 1000);
      this.authTimer.unref();

      const keepAliveMs = Math.max(250, this.secretData?.keepAlive ?? 1000);
      this.timeoutTimer = setInterval(() => {
        if (this.connected && Date.now() - this.lastKeepAliveMs > keepAliveMs * 10) {
          this.lastError = 'SVC UDP keep-alive timeout';
          this.handleUdpDrop('timeout');
        }
      }, keepAliveMs);
      this.timeoutTimer.unref();
    });
  }

  private sendAuthOrCheck(): void {
    if (!this.secretData) {
      return;
    }
    if (!this.authenticated) {
      this.sendUdp({
        id: SvcUdpPacketId.Authenticate,
        playerUuid: this.secretData.playerUuid,
        secret: this.secretData.secret,
      });
    } else if (!this.connected) {
      this.sendUdp({
        id: SvcUdpPacketId.ConnectionCheck,
        nonce: this.authNonce,
      });
    }
  }

  private handleUdpPacket(raw: Buffer): void {
    if (!this.secretData) {
      return;
    }
    let msg: SvcUdpMessage | null;
    try {
      msg = decodeServerUdpDatagram(raw, this.secretData.secret, this.compatVersion, this.cipherMode);
    } catch {
      return;
    }
    if (!msg) {
      return;
    }

    if (
      this.connected &&
      (msg.id === SvcUdpPacketId.KeepAlive ||
        msg.id === SvcUdpPacketId.Ping ||
        msg.id === SvcUdpPacketId.PlayerSound ||
        msg.id === SvcUdpPacketId.GroupSound ||
        msg.id === SvcUdpPacketId.LocationSound)
    ) {
      this.lastKeepAliveMs = Date.now();
    }

    switch (msg.id) {
      case SvcUdpPacketId.AuthenticateAck: {
        if (!this.authenticated) {
          this.authenticated = true;
          this.authNonce = msg.nonce;
          this.sendAuthOrCheck();
        }
        break;
      }
      case SvcUdpPacketId.ConnectionCheckAck: {
        if (this.authenticated && !this.connected) {
          this.connected = true;
          this.lastKeepAliveMs = Date.now();
          this.lastError = undefined;
          if (this.authTimer) {
            clearInterval(this.authTimer);
            this.authTimer = null;
          }
          this.emit('notice', 'info', `SVC UDP connected (v${this.compatVersion})`);
          this.emit('connected');
          this.emitState();
        }
        break;
      }
      case SvcUdpPacketId.KeepAlive: {
        this.lastKeepAliveMs = Date.now();
        this.sendUdp({ id: SvcUdpPacketId.KeepAlive });
        break;
      }
      case SvcUdpPacketId.Ping: {
        this.sendUdp(msg);
        break;
      }
      case SvcUdpPacketId.PlayerSound: {
        this.emit('audio', {
          channelId: msg.channelId,
          senderUuid: msg.sender,
          opusData: msg.data,
          sequence: msg.sequenceNumber,
          kind: 'player',
          whispering: msg.whispering,
          distance: msg.distance,
          category: msg.category,
        });
        break;
      }
      case SvcUdpPacketId.GroupSound: {
        this.emit('audio', {
          channelId: msg.channelId,
          senderUuid: msg.sender,
          opusData: msg.data,
          sequence: msg.sequenceNumber,
          kind: 'group',
          whispering: false,
          category: msg.category,
        });
        break;
      }
      case SvcUdpPacketId.LocationSound: {
        this.emit('audio', {
          channelId: msg.channelId,
          senderUuid: msg.sender,
          opusData: msg.data,
          sequence: msg.sequenceNumber,
          kind: 'location',
          whispering: false,
          distance: msg.distance,
          location: msg.location,
          category: msg.category,
        });
        break;
      }
      default:
        break;
    }
  }

  private sendUdp(msg: SvcUdpMessage): void {
    if (!this.socket || !this.secretData || !this.voiceTarget) {
      return;
    }
    const headerId =
      this.compatVersion >= 21 ? this.secretData.connectionId : this.secretData.playerUuid;
    const datagram = encodeClientUdpDatagram(
      headerId,
      this.secretData.secret,
      msg,
      this.compatVersion,
      this.cipherMode,
    );
    this.socket.send(datagram, this.voiceTarget.port, this.voiceTarget.host);
  }

  private handleUdpDrop(reason: string): void {
    this.clearTimers();
    this.closeSocket();
    const wasConnected = this.isConnected();
    this.authenticated = false;
    this.connected = false;
    this.authNonce = undefined;
    if (wasConnected) {
      this.emit('disconnected', reason);
    }
    this.emitState();

    if (this.secretData && this.voiceTarget && !this.reconnectTimer) {
      const delay = this.options.reconnectDelayMs ?? 3_000;
      this.reconnectTimer = setTimeout(() => {
        this.reconnectTimer = null;
        if (reason === 'timeout') {
          this.emit('notice', 'info', 'SVC UDP timed out, requesting fresh secret...');
          this.requestSecret(this.compatVersion);
        }
        if (this.secretData && this.voiceTarget) {
          this.connectUdp();
        }
      }, delay);
      this.reconnectTimer.unref();
    }
  }

  private closeSocket(): void {
    if (this.socket) {
      try {
        this.socket.close();
      } catch {
        // Ignore already-closed socket
      }
      this.socket = null;
    }
  }

  private clearProbeTimer(): void {
    if (this.probeTimer) {
      clearTimeout(this.probeTimer);
      this.probeTimer = null;
    }
  }

  private clearTimers(): void {
    this.clearProbeTimer();
    if (this.authTimer) {
      clearInterval(this.authTimer);
      this.authTimer = null;
    }
    if (this.timeoutTimer) {
      clearInterval(this.timeoutTimer);
      this.timeoutTimer = null;
    }
    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
  }

  private emitState(): void {
    this.emit('state', this.getSnapshot());
  }
}
