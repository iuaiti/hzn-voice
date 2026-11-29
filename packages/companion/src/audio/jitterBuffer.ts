import { FRAME_SAMPLES } from './vad.js';

export interface QueuedOpusPacket {
  sequence: bigint;
  opusData: Buffer;
}

export interface ChannelDecoder {
  decode(opusData: Buffer): Int16Array;
  decodePlc(frameSamples?: number): Int16Array;
  reset(): void;
  close(): void;
}

/**
 * Per-speaker sequence-ordered jitter buffer with Packet Loss Concealment (PLC).
 */
export class JitterBuffer {
  private readonly queue = new Map<bigint, Buffer>();
  private nextExpectedSeq: bigint | null = null;
  private started = false;
  private consecutiveMissing = 0;
  private lastPacketAtMs = 0;

  constructor(
    private readonly decoder: ChannelDecoder,
    private readonly targetBufferFrames = 2,
    private readonly maxBufferFrames = 16,
    private readonly maxPlcFrames = 3,
  ) {}

  push(seq: bigint, opusData: Buffer, nowMs = Date.now()): void {
    this.lastPacketAtMs = nowMs;

    if (opusData.length === 0) {
      // Stop-talking packet from SVC/HZN clears buffered state cleanly.
      this.queue.clear();
      this.nextExpectedSeq = null;
      this.started = false;
      this.consecutiveMissing = 0;
      this.decoder.reset();
      return;
    }

    if (this.nextExpectedSeq === null) {
      this.nextExpectedSeq = seq;
    } else if (!this.started) {
      // Allow out-of-order arrivals before initial playout starts.
      if (seq < this.nextExpectedSeq) {
        this.nextExpectedSeq = seq;
      }
    } else if (seq < this.nextExpectedSeq) {
      // Late or duplicate packet behind active playout cursor; if way behind (stream reset), re-sync.
      if (this.nextExpectedSeq - seq > 50n) {
        this.queue.clear();
        this.nextExpectedSeq = seq;
        this.started = false;
        this.consecutiveMissing = 0;
        this.decoder.reset();
      } else {
        return;
      }
    }

    this.queue.set(seq, opusData);
    while (this.queue.size > this.maxBufferFrames) {
      const oldest = [...this.queue.keys()].sort((a, b) => (a < b ? -1 : 1))[0];
      if (oldest === undefined) break;
      this.queue.delete(oldest);
      if (this.nextExpectedSeq !== null && oldest >= this.nextExpectedSeq) {
        this.nextExpectedSeq = oldest + 1n;
      }
    }
  }

  /**
   * Pops the next 20 ms mono PCM frame if playout is ready, or returns null if idle.
   */
  popFrame(): Int16Array | null {
    if (this.nextExpectedSeq === null) {
      return null;
    }

    // Initial jitter cushion before starting playout.
    if (!this.started) {
      if (this.queue.size < this.targetBufferFrames) {
        return null;
      }
      const minSeq = [...this.queue.keys()].sort((a, b) => (a < b ? -1 : 1))[0];
      if (minSeq === undefined) {
        return null;
      }
      this.nextExpectedSeq = minSeq;
      this.started = true;
    }

    const pkt = this.queue.get(this.nextExpectedSeq);
    if (pkt) {
      this.queue.delete(this.nextExpectedSeq);
      this.nextExpectedSeq++;
      this.consecutiveMissing = 0;
      try {
        return this.decoder.decode(pkt);
      } catch {
        return this.decoder.decodePlc(FRAME_SAMPLES);
      }
    }

    if (this.queue.size === 0 && this.consecutiveMissing >= this.maxPlcFrames) {
      return null;
    }

    // Conceal lost frame while packets remain queued or briefly after a drop.
    this.nextExpectedSeq++;
    this.consecutiveMissing++;
    if (this.consecutiveMissing <= this.maxPlcFrames) {
      return this.decoder.decodePlc(FRAME_SAMPLES);
    }
    return null;
  }

  isIdle(nowMs = Date.now(), timeoutMs = 2000): boolean {
    return this.queue.size === 0 && nowMs - this.lastPacketAtMs > timeoutMs;
  }

  close(): void {
    this.queue.clear();
    this.decoder.close();
  }
}
