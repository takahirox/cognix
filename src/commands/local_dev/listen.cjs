const dns = require('node:dns');
const { Server, Socket, isIP } = require('node:net');
const { addAbortListener } = require('node:events');
const { setInterval, clearInterval } = require('node:timers');
const { errno } = require('node:os').constants;
const { getSystemErrorName } = require('node:util');
const { TCP, constants } = process.binding('tcp_wrap');
const listen = Server.prototype.listen;
const lookup = dns.lookup;
const lookupPromise = dns.promises.lookup;

// Use the same order for localhost listeners and clients. Both values of
// the legacy verbatim option put IPv4 first for our local address list.
function localhostFamily(options) {
    if (options?.order == null && options?.verbatim != null) return 4;
    return (options?.order ?? dns.getDefaultResultOrder()) === 'ipv6first' ? 6 : 4;
}

// Let Node handle numeric addresses unless the caller needs both families.
function localhostTarget(options) {
    const family = typeof options === 'number' ? options : options?.family;
    const preferred = family || localhostFamily(options);
    if (!family && options?.all) {
        const addresses = [{address: '127.0.0.1', family: 4}, {address: '::1', family: 6}];
        if (preferred === 6) addresses.reverse();
        return addresses;
    }
    return preferred === 6 || preferred === 'IPv6' ? '::1' : '127.0.0.1';
}

dns.lookup = function (host, options, callback) {
    if (host !== 'localhost') return lookup.apply(this, arguments);
    const target = localhostTarget(options);
    if (Array.isArray(target)) return process.nextTick(callback, null, target);
    return lookup(target, options, callback);
};

dns.promises.lookup = function (host, options) {
    if (host !== 'localhost') return lookupPromise.apply(this, arguments);
    const target = localhostTarget(options);
    if (Array.isArray(target)) return Promise.resolve(target);
    return lookupPromise(target, options);
};

// Node fills in a wildcard for a missing localAddress after resolving the
// destination. Remember omissions per socket so explicit wildcards stay denied.
const implicitSource = new WeakSet();
const connect = Socket.prototype.connect;
Socket.prototype.connect = function (...args) {
    // net.createConnection passes a normalized [options, callback] pair.
    const [options, callback] = Array.isArray(args[0]) ? args[0] : args;
    if (options?.localPort && options.localAddress === undefined) implicitSource.add(this);
    else implicitSource.delete(this);

    // Node omits localAddress from the lookup options. Constrain the default
    // localhost lookup before Node tries to bind a mismatched source.
    if (options?.localAddress && (!options.host || options.host === 'localhost') &&
        !options.family && options.lookup == null) {
        return connect.call(this, {...options, family: isIP(options.localAddress)}, callback);
    }
    return connect.apply(this, args);
};

// Node binds the source on its TCP handle just before connect(). Adopt a
// host-bound socket here so Node still connects under the job's outbound rules.
for (const [method, address, family] of [['bind', '127.0.0.1', 4], ['bind6', '::1', 6]]) {
    const bind = TCP.prototype[method];
    TCP.prototype[method] = function (host, port = 0) {
        if (host === (family === 4 ? '0.0.0.0' : '::') && implicitSource.has(this.owner))
            host = address;
        if (host !== address || !Number.isInteger(port) || port < 0 || port > 65535 || this.fd >= 0)
            return bind.apply(this, arguments);
        const fd = require('./claim.node').claim(__dirname + '/claim', family, port, false);
        if (fd < 0) return fd;
        const status = this.open(fd);
        if (status) require('node:fs').closeSync(fd);
        return status;
    };
}

// Adopt a host listener. libuv's normal fd path calls listen() a second
// time, which Seatbelt must deny to prevent implicit wildcard listeners.
Server.prototype.listen = function (...args) {
    // An omitted host defaults to loopback here. An explicit wildcard
    // still goes through the native (denied) path.
    const options = args[0] !== null && typeof args[0] === 'object' ? args[0] : {
        port: typeof args[0] === 'function' ? 0 : args[0],
        host: typeof args[1] === 'string' ? args[1] : undefined
    };
    const host = options.host ?? '127.0.0.1';
    const family = host === 'localhost' ? localhostFamily() :
        host === '127.0.0.1' ? 4 : host === '::1' ? 6 : 0;
    const port = Number(options.port ?? 0);
    if (!family || !('port' in options) || !Number.isInteger(port) || port < 0 || port > 65535 ||
        this.listening || options.fd !== undefined || options.handle || options.path)
        return listen.apply(this, args);

    // Like Node, keep the one-shot callback registered across failed binds.
    const callback = args.at(-1);
    if (typeof callback === 'function') this.once('listening', callback);
    const addon = require('./claim.node');
    // Node skips its signal handling when listen() adopts a TCP handle.
    // Scope the subscription to this listen, even if the server is reused.
    const signal = options.signal;
    const abort = () => {
        if (this._handle === handle) this.close();
    };
    const subscription = signal === undefined || signal?.aborted
        ? undefined : addAbortListener(signal, abort);
    const fd = addon.claim(__dirname + '/claim', family, port, true);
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
    const { port: _, host: __, ...rest } = options;
    return listen.call(this, { ...rest, handle });
};
