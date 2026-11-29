import {
  type CompanionStatusMessage,
  type ProtocolKind,
  type VoiceAdapter,
  type VoiceAdapterStateSnapshot,
} from '@hzn-voice/protocol-common';
import {
  AudioEngine,
  HeadlessLoopbackBackend,
  NativeCpalBackend,
  resolveAudioHelperPath,
  type ActivationMode,
  type AudioBackend,
} from './audio/index.js';
import { HznAdapter } from './hzn/index.js';
import { IpcManager } from './ipc/index.js';
import { McProxy } from './proxy/index.js';
import { SvcAdapter } from './svc/index.js';

export interface CompanionConfig {
  protocol: 'auto' | 'svc' | 'hzn';
  listenHost: string;
  listenPort: number;
  targetHost: string;
  targetPort: number;
  hznServerUrl?: string;
  hznSharedSecret?: string;
  hznToken?: string;
  horizonDir?: string;
  audioMode: 'auto' | 'native' | 'headless';
  inputDevice?: string;
  outputDevice?: string;
  activationMode: ActivationMode;
  pttToggle: boolean;
  vadThresholdDb: number;
  micGain: number;
  svcCompatVersion: 'auto' | 21 | 20 | 18;
  playerUuid?: string;
  playerName?: string;
  onLog?: (msg: string) => void;
}

function extractRemoteHost(address?: string): string | null {
  if (!address) {
    return null;
  }
  const trimmed = address.trim();
  if (!trimmed) {
    return null;
  }
  let host = trimmed;
  if (trimmed.startsWith('[')) {
    const endBracket = trimmed.indexOf(']');
    if (endBracket > 1) {
      host = trimmed.slice(1, endBracket);
    }
  } else {
    const firstColon = trimmed.indexOf(':');
    const lastColon = trimmed.lastIndexOf(':');
    if (firstColon > 0 && firstColon === lastColon) {
      host = trimmed.slice(0, firstColon);
    }
  }
  const lower = host.toLowerCase();
  if (!host || lower === '127.0.0.1' || lower === 'localhost' || lower === '::1') {
    return null;
  }
  return host;
}

export class CompanionRuntime {
  readonly proxy: McProxy | null;
  readonly ipc: IpcManager;
  readonly audioEngine: AudioEngine;
  readonly backend: AudioBackend;

  private activeAdapter: VoiceAdapter | null = null;
  private svcAdapter: SvcAdapter | null = null;
  private hznAdapter: HznAdapter | null = null;
  private statusTimer: NodeJS.Timeout | null = null;

  private controlState = {
    pttActive: false,
    whispering: false,
    muted: false,
    deafened: false,
    disabled: false,
    micTest: false,
  };

  private resolvedMcServerHost: string;
  private playerUuid: string;
  private playerName: string;
  private lastError: string | undefined;

  constructor(private readonly config: CompanionConfig) {
    this.resolvedMcServerHost = config.targetHost;
    this.playerUuid = config.playerUuid ?? '00000000-0000-4000-8000-000000000001';
    this.playerName = config.playerName ?? 'HorizonPlayer';

    if (config.audioMode === 'headless') {
      this.backend = new HeadlessLoopbackBackend();
    } else {
      const helper = resolveAudioHelperPath();
      if (helper) {
        this.backend = new NativeCpalBackend(helper);
      } else if (config.audioMode === 'native') {
        throw new Error('hzn-audio-io native audio helper binary not found');
      } else {
        this.backend = new HeadlessLoopbackBackend();
      }
    }

    this.audioEngine = new AudioEngine(this.backend, {
      inputDevice: config.inputDevice,
      outputDevice: config.outputDevice,
      activationMode: config.activationMode,
      pttToggle: config.pttToggle,
      vadThresholdDb: config.vadThresholdDb,
      micGain: config.micGain,
    });

    this.proxy =
      config.targetHost && config.targetPort > 0
        ? new McProxy({
            listenHost: config.listenHost,
            listenPort: config.listenPort,
            targetHost: config.targetHost,
            targetPort: config.targetPort,
          })
        : null;

    this.ipc = new IpcManager(this.proxy, config.horizonDir);
    this.wireEvents();
  }

  async start(): Promise<{ proxyPort?: number }> {
    await this.audioEngine.start((status) => {
      this.config.onLog?.(`Audio: ${status}`);
      if (status.startsWith('stderr:')) {
        this.lastError = status;
      }
    });
    this.ipc.start(50);

    let proxyPort: number | undefined;
    if (this.proxy) {
      const bound = await this.proxy.start();
      proxyPort = bound.port;
    }

    if (this.config.protocol === 'hzn' && this.config.hznServerUrl) {
      await this.startHznAdapter();
    }

    this.statusTimer = setInterval(() => this.pushStatusSnapshot(), 250);
    this.statusTimer.unref();
    this.pushStatusSnapshot();

    return { proxyPort };
  }

  async stop(): Promise<void> {
    if (this.statusTimer) {
      clearInterval(this.statusTimer);
      this.statusTimer = null;
    }
    this.activeAdapter?.disconnect();
    this.activeAdapter = null;
    this.svcAdapter = null;
    this.hznAdapter = null;
    this.audioEngine.attachAdapter(null);
    this.ipc.stop();
    await this.proxy?.stop();
    await this.audioEngine.stop();
  }

  getStatusSnapshot(): Omit<CompanionStatusMessage, 'type' | 'v' | 'seq'> {
    const adapterSnap: VoiceAdapterStateSnapshot | null = this.activeAdapter?.getSnapshot() ?? null;
    const telemetry = this.audioEngine.getTelemetry();
    const protocol: ProtocolKind = adapterSnap?.protocol ?? 'none';

    return {
      connected: adapterSnap?.connected ?? false,
      protocol,
      svcCompatVersion: adapterSnap?.compatVersion,
      serverHost: adapterSnap?.serverHost,
      muted: this.controlState.muted,
      deafened: this.controlState.deafened,
      disabled: this.controlState.disabled,
      transmitting: telemetry.transmitting,
      whispering: telemetry.whispering,
      micLevelDb: Math.round(telemetry.micLevelDb),
      selfUuid: adapterSnap?.selfUuid ?? this.playerUuid,
      talkingUuids: telemetry.talkingUuids,
      players: adapterSnap?.players ?? [],
      groups: adapterSnap?.groups ?? [],
      myGroupId: adapterSnap?.myGroupId,
      activationMode: this.audioEngine.getActivationMode(),
      lastError: adapterSnap?.lastError ?? this.lastError,
    };
  }

  private pushStatusSnapshot(): void {
    this.ipc.sendStatus(this.getStatusSnapshot());
  }

  private ensureSvcAdapter(): SvcAdapter {
    if (this.svcAdapter) {
      return this.svcAdapter;
    }
    const svc = new SvcAdapter({
      mcServerHost: this.resolvedMcServerHost,
      preferredCompatVersion: this.config.svcCompatVersion,
      sendPluginPayload: (channel, data) => {
        this.ipc.sendSvcClientPayload(channel, data);
      },
    });
    this.attachAdapter(svc);
    this.svcAdapter = svc;
    return svc;
  }

  private async startHznAdapter(): Promise<void> {
    if (!this.config.hznServerUrl) {
      return;
    }
    const hzn = new HznAdapter({
      serverUrl: this.config.hznServerUrl,
      playerUuid: this.playerUuid,
      playerName: this.playerName,
      sharedSecret: this.config.hznSharedSecret,
      bearerToken: this.config.hznToken,
    });
    this.attachAdapter(hzn);
    this.hznAdapter = hzn;
    try {
      await hzn.connect();
    } catch (err) {
      this.lastError = err instanceof Error ? err.message : String(err);
      this.pushStatusSnapshot();
    }
  }

  private attachAdapter(adapter: VoiceAdapter): void {
    if (this.activeAdapter && this.activeAdapter !== adapter) {
      this.activeAdapter.disconnect();
    }
    this.activeAdapter = adapter;
    this.audioEngine.attachAdapter(adapter);
    adapter.setClientState(this.controlState.muted, this.controlState.disabled);

    adapter.on('audio', (frame) => {
      this.audioEngine.handleIncomingAudio(frame);
    });
    adapter.on('state', () => {
      this.pushStatusSnapshot();
    });
    adapter.on('connected', () => {
      const snap = adapter.getSnapshot();
      this.config.onLog?.(
        `Voice connected (${snap.protocol}${snap.compatVersion ? ` v${snap.compatVersion}` : ''} -> ${snap.serverHost ?? 'unknown'})`,
      );
      this.pushStatusSnapshot();
    });
    adapter.on('disconnected', (reason) => {
      this.config.onLog?.(`Voice disconnected (${reason ?? 'closed'})`);
      this.pushStatusSnapshot();
    });
    adapter.on('notice', (level, text) => {
      this.config.onLog?.(`[${level}] ${text}`);
      this.ipc.sendNotice(level, text);
    });
  }

  private wireEvents(): void {
    if (this.proxy) {
      this.proxy.on('clientConnected', (info) => {
        this.config.onLog?.(`Proxy client connected (protocol=${info.protocolVersion})`);
      });
      this.proxy.on('loginSuccess', (uuid, name) => {
        this.playerUuid = uuid;
        this.playerName = name;
        this.config.onLog?.(`Proxy login success: ${name} (${uuid})`);
      });
      this.proxy.on('enterPlay', () => {
        if (this.config.protocol !== 'hzn') {
          this.ensureSvcAdapter().startProactiveHandshake(400, 2000);
        }
      });
      this.proxy.on('registerChannels', (side, channels) => {
        if (side === 'server' && this.config.protocol !== 'hzn') {
          const svcChannels = channels.filter((c) => c.startsWith('voicechat:'));
          if (svcChannels.length > 0) {
            this.config.onLog?.(`Server registered SVC channels: ${svcChannels.join(', ')}`);
            this.ensureSvcAdapter().onServerRegisteredChannels(channels);
          }
        }
      });
      this.proxy.on('svcPayload', (side, channel, data) => {
        if (side === 'server' && this.config.protocol !== 'hzn') {
          this.ensureSvcAdapter().onServerPluginPayload(channel, data);
        }
      });
      this.proxy.on('clientDisconnected', () => {
        this.config.onLog?.('Proxy client disconnected');
        this.svcAdapter?.disconnect();
      });
      this.proxy.on('onlineModePassthrough', () => {
        this.config.onLog?.(
          'Online-mode server detected: switched proxy to raw passthrough (using HMod file IPC)',
        );
        this.ipc.sendNotice(
          'info',
          'Online-mode server detected: using raw passthrough + HMod relay',
        );
      });
      this.proxy.on('error', (err) => {
        this.config.onLog?.(`Proxy error: ${err.message}`);
        this.lastError = err.message;
      });
    }

    this.ipc.on('hello', (msg) => {
      if (msg.playerUuid) this.playerUuid = msg.playerUuid;
      if (msg.playerName) this.playerName = msg.playerName;
      this.config.onLog?.(
        `HMod hello: player=${msg.playerName ?? msg.playerUuid ?? 'unknown'} server=${msg.serverAddress ?? 'unknown'} transport=${msg.transport} v${msg.modVersion}`,
      );
      if (!this.ipc.isProxyInBandActive()) {
        const remoteHost = extractRemoteHost(msg.serverAddress);
        if (remoteHost) {
          this.resolvedMcServerHost = remoteHost;
          this.svcAdapter?.setServerHost(remoteHost);
        }
      }
      if (this.config.protocol === 'hzn' && this.config.hznServerUrl && !this.hznAdapter?.isConnected()) {
        void this.startHznAdapter();
      } else if (this.config.protocol !== 'hzn') {
        this.ensureSvcAdapter().startProactiveHandshake(400, 2000);
      }
      this.pushStatusSnapshot();
    });

    this.ipc.on('control', (ctrl) => {
      if (
        (ctrl.activationMode === 'ptt' || ctrl.activationMode === 'vad') &&
        ctrl.activationMode !== this.audioEngine.getActivationMode()
      ) {
        this.audioEngine.setActivationConfig({ mode: ctrl.activationMode });
        this.config.onLog?.(`Activation mode -> ${ctrl.activationMode}`);
      }
      this.controlState = {
        pttActive: ctrl.pttActive,
        whispering: ctrl.whispering,
        muted: ctrl.muted,
        deafened: ctrl.deafened,
        disabled: ctrl.disabled,
        micTest: ctrl.micTest,
      };
      this.audioEngine.setControlState(ctrl);
      this.pushStatusSnapshot();
    });

    this.ipc.on('spatial', (sp) => {
      this.audioEngine.updateSpatial(sp.listener, sp.players);
      this.activeAdapter?.updatePosition(sp.listener, sp.dimension);
    });

    this.ipc.on('svcServerPayload', (channel, data) => {
      if (this.config.protocol === 'hzn') {
        return;
      }
      const svc = this.ensureSvcAdapter();
      if (channel === 'minecraft:register') {
        const channels = data
          .toString('utf8')
          .split('\0')
          .map((s) => s.trim())
          .filter(Boolean);
        svc.onServerRegisteredChannels(channels);
      } else {
        svc.onServerPluginPayload(channel, data);
      }
    });

    this.ipc.on('groupAction', (act) => {
      if (!this.activeAdapter) {
        return;
      }
      if (act.action === 'create' && act.name) {
        this.activeAdapter.createGroup(act.name, act.password, act.groupType ?? 'normal');
      } else if (act.action === 'join' && act.groupId) {
        this.activeAdapter.joinGroup(act.groupId, act.password);
      } else if (act.action === 'leave') {
        this.activeAdapter.leaveGroup();
      }
    });

    this.ipc.on('disconnect', () => {
      this.svcAdapter?.disconnect();
      this.hznAdapter?.disconnect();
      this.pushStatusSnapshot();
    });
  }
}
