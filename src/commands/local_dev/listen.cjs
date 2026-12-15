// Use Node's existing TCP descriptor support for explicit loopback listeners.
const { Server } = require('node:net');
const listen = Server.prototype.listen;
const selectedPort = Number('@PORT@');
Server.prototype.listen = function (...args) {
    const options = typeof args[0] === 'object' ? args[0] : {port: args[0], host: args[1]};
    const endpoint = options?.host === '127.0.0.1' ? 'v4' : options?.host === '::1' ? 'v6' : null;
    if (!endpoint || Number(options.port) !== selectedPort) return listen.apply(this, args);
    const claim = require('./claim.node');
    const fd = claim(__dirname + '/' + endpoint);
    if (fd < 0) throw new Error('Loopback socket unavailable');
    const callback = args.at(-1);
    const { port, host, ...rest } = options;
    return listen.call(this, { ...rest, fd }, typeof callback === 'function' ? callback : undefined);
};
