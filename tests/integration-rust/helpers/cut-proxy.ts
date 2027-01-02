import * as net from 'net';

/**
 * A TCP proxy that can lose its connections, for tests of a reconnect.
 *
 * Pipes every accepted socket to the server port. `cut()` destroys every piped
 * pair and refuses new connections until `heal()`. A failed upstream connect
 * (the server is down) destroys the accepted socket at once, so the client sees
 * a closed socket and backs off instead of waiting for its connection timeout.
 */
export class CutProxy {
  private server: net.Server | null = null;
  private sockets = new Set<net.Socket>();
  private accepting = true;
  port = 0;

  constructor(private readonly upstreamPort: number) {}

  async start(): Promise<void> {
    this.server = net.createServer((downstream) => {
      if (!this.accepting) {
        downstream.on('error', () => {});
        downstream.destroy();
        return;
      }
      const upstream = net.connect(this.upstreamPort, '127.0.0.1');
      const destroyPair = (): void => {
        downstream.destroy();
        upstream.destroy();
        this.sockets.delete(downstream);
        this.sockets.delete(upstream);
      };
      for (const socket of [downstream, upstream]) {
        this.sockets.add(socket);
        socket.on('error', destroyPair);
        socket.on('close', destroyPair);
      }
      downstream.pipe(upstream);
      upstream.pipe(downstream);
    });
    await new Promise<void>((resolve) => this.server!.listen(0, '127.0.0.1', resolve));
    this.port = (this.server.address() as net.AddressInfo).port;
  }

  cut(): void {
    this.accepting = false;
    for (const socket of this.sockets) socket.destroy();
    this.sockets.clear();
  }

  heal(): void {
    this.accepting = true;
  }

  async close(): Promise<void> {
    this.cut();
    await new Promise<void>((resolve) =>
      this.server ? this.server.close(() => resolve()) : resolve(),
    );
  }
}
