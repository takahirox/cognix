// Adopt a host listener. libuv's normal fd path calls listen() a second
// time, which Seatbelt must deny to prevent implicit wildcard listeners.
const { Server } = require('node:net');
const { addAbortListener } = require('node:events');
const { setInterval, clearInterval } = require('node:timers');
const { errno } = require('node:os').constants;
const { getSystemErrorName } = require('node:util');
const listen = Server.prototype.listen;

Server.prototype.listen = function (...args) {
    // An omitted host defaults to loopback here. An explicit wildcard
    // still goes through the native (denied) path.
    const options = args[0] !== null && typeof args[0] === 'object' ? args[0] : {
        port: typeof args[0] === 'function' ? 0 : args[0],
        host: typeof args[1] === 'string' ? args[1] : undefined
    };
    const host = options.host ?? '127.0.0.1';
    const family = host === '127.0.0.1' || host === 'localhost' ? 4 : host === '::1' ? 6 : 0;
    const port = Number(options.port ?? 0);
    if (!family || !('port' in options) || !Number.isInteger(port) || port < 0 || port > 65535 ||
        this.listening || options.fd !== undefined || options.handle || options.path)
        return listen.apply(this, args);

    const addon = require('./claim.node');
    const { TCP, constants } = process.binding('tcp_wrap');
    // Node skips its signal handling when listen() adopts a TCP handle.
    // Scope the subscription to this listen, even if the server is reused.
    const signal = options.signal;
    const abort = () => {
        if (this._handle === handle) this.close();
    };
    const subscription = signal === undefined || signal?.aborted
        ? undefined : addAbortListener(signal, abort);
    const fd = addon.claim(__dirname + '/claim', family, port);
    if (fd < 0) {
        subscription?.[Symbol.dispose]();
        const code = getSystemErrorName(fd);
        const error = Object.assign(new Error(`listen ${code} ${host}:${port}`),
            {code, errno: fd, syscall: 'listen', address: host, port});
        process.nextTick(() => this.emit('error', error));
        return this;
    }

    const handle = new TCP(constants.SERVER);
    handle.listen = () => {
        const error = handle.open(fd);
        if (error) {
            subscription?.[Symbol.dispose]();
            require('node:fs').closeSync(fd);
            return error;
        }
        // Feed accepted sockets to Node's ordinary connection handler so
        // address(), connection counting, HTTP and close() stay on Node.
        const timer = setInterval(() => {
            for (let i = 0; i < 64 && this._handle === handle; i++) {
                const incoming = addon.accept(fd);
                if (incoming === -errno.EAGAIN) break;
                if (incoming < 0) return handle.onconnection(incoming);
                const client = new TCP(constants.SOCKET);
                const status = client.open(incoming);
                if (status) {
                    require('node:fs').closeSync(incoming);
                    client.close();
                    return handle.onconnection(status);
                }
                handle.onconnection(0, client);
            }
        }, 5);
        handle.unref = () => timer.unref();
        handle.ref = () => timer.ref();
        handle.close = (...closeArgs) => {
            subscription?.[Symbol.dispose]();
            clearInterval(timer);
            TCP.prototype.close.apply(handle, closeArgs);
        };
        return 0;
    };
    if (signal?.aborted) process.nextTick(abort);
    const callback = args.at(-1);
    const { port: _, host: __, ...rest } = options;
    return listen.call(this, { ...rest, handle }, typeof callback === 'function' ? callback : undefined);
};
