"""Independent API test client. Exercise the wire without the production CLI."""
import base64
import hashlib
import json
import os
import socket
import ssl
import struct
import subprocess


# ---- the host's key, read off its certificate ----

def der_tlv(b, i):
    """The TLV at b[i]: its tag, where its content starts, and where it ends."""
    tag = b[i]
    n = b[i + 1]
    j = i + 2
    if n & 0x80:
        count = n & 0x7F
        n = int.from_bytes(b[j:j + count], 'big')
        j += count
    return tag, j, j + n


def spki(cert_der):
    """The SubjectPublicKeyInfo of a certificate, its whole TLV: past the
    TBSCertificate's version, serial, signature, issuer, validity and
    subject."""
    _, c0, _ = der_tlv(cert_der, 0)            # Certificate
    _, t0, t1 = der_tlv(cert_der, c0)          # TBSCertificate
    i = t0
    if cert_der[i] == 0xA0:                    # [0] version
        i = der_tlv(cert_der, i)[2]
    for _ in range(5):                         # serial .. subject
        i = der_tlv(cert_der, i)[2]
    _, _, end = der_tlv(cert_der, i)
    return cert_der[i:end]


def fingerprint(cert_der):
    return hashlib.sha256(spki(cert_der)).hexdigest()


def pem_cert(path):
    with open(path) as f:
        return ssl.PEM_cert_to_DER_cert(f.read())


# ---- a connection ----

class Api:
    def __init__(self, host, port, cert, key, pin, timeout=30):
        self.host, self.port, self.pin, self.timeout = host, port, (pin or '').lower(), timeout
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        ctx.minimum_version = ssl.TLSVersion.TLSv1_3
        # No CA vouches for a host: its key is pinned, and checked below
        ctx.check_hostname = False
        ctx.verify_mode = ssl.CERT_NONE
        ctx.load_cert_chain(cert, key)
        ctx.set_alpn_protocols(['nos-api/1', 'http/1.1'])
        self.ctx = ctx
        self.sock = None

    def connect(self):
        raw = socket.create_connection((self.host, self.port), timeout=self.timeout)
        sock = self.ctx.wrap_socket(raw, server_hostname=self.host)
        der = sock.getpeercert(binary_form=True)
        got = fingerprint(der)
        if self.pin and got != self.pin:
            sock.close()
            raise ssl.SSLError('the host shows the key %s, not the one pinned (%s)' % (got, self.pin))
        self.sock = sock
        self.buf = b''
        return got

    def close(self):
        if self.sock:
            try:
                self.sock.close()
            except OSError:
                pass
            self.sock = None

    def _read_more(self):
        data = self.sock.recv(65536)
        if not data:
            raise ConnectionError('the host closed the connection')
        self.buf += data

    def _head(self):
        while b'\r\n\r\n' not in self.buf:
            self._read_more()
        head, self.buf = self.buf.split(b'\r\n\r\n', 1)
        lines = head.decode('latin-1').split('\r\n')
        status = int(lines[0].split()[1])
        headers = {}
        for line in lines[1:]:
            k, _, v = line.partition(':')
            headers[k.strip().lower()] = v.strip()
        return status, headers

    def request(self, method, path, body=None, headers=None):
        """One request on the kept-alive connection: its status, headers and
        body (JSON parsed when it is JSON)."""
        reused = self.sock is not None
        if self.sock is None:
            self.connect()
        data = b'' if body is None else (body if isinstance(body, bytes) else json.dumps(body).encode())
        lines = ['%s %s HTTP/1.1' % (method, path), 'Host: %s' % self.host, 'Content-Length: %d' % len(data)]
        if data:
            lines.append('Content-Type: application/json')
        for k, v in (headers or {}).items():
            lines.append('%s: %s' % (k, v))
        request = ('\r\n'.join(lines) + '\r\n\r\n').encode() + data
        try:
            self.sock.sendall(request)
        except OSError:
            if not reused:
                raise
            # A kept-alive connection the host let go while it said nothing
            # (api.toml's idle_secs): the request never reached it, so it
            # goes again on a new one
            self.close()
            self.connect()
            self.sock.sendall(request)
        status, hdrs = self._head()
        # A HEAD's answer, a 204's and a 304's have no body, whatever their
        # Content-Length says
        n = 0 if method == 'HEAD' or status in (204, 304) else int(hdrs.get('content-length', '0'))
        while len(self.buf) < n:
            self._read_more()
        payload, self.buf = self.buf[:n], self.buf[n:]
        if hdrs.get('connection', '').lower() == 'close':
            self.close()
        if hdrs.get('content-type', '').startswith('application/json') and payload:
            return status, hdrs, json.loads(payload)
        return status, hdrs, payload

    # ---- the WebSocket ----

    def stream(self, query=''):
        """/v1/stream opened: messages, one at a time, through `messages`."""
        if self.sock is None:
            self.connect()
        key = base64.b64encode(os.urandom(16)).decode()
        req = ('GET /v1/stream%s HTTP/1.1\r\nHost: %s\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n'
               'Sec-WebSocket-Key: %s\r\nSec-WebSocket-Version: 13\r\n\r\n') % (query, self.host, key)
        self.sock.sendall(req.encode())
        status, hdrs = self._head()
        want = base64.b64encode(hashlib.sha1((key + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11').encode()).digest())
        if status != 101 or hdrs.get('sec-websocket-accept', '').encode() != want:
            raise ConnectionError('no WebSocket: %d %s' % (status, hdrs))

    def _frame_out(self, opcode, payload):
        mask = os.urandom(4)
        head = bytes([0x80 | opcode])
        n = len(payload)
        if n < 126:
            head += bytes([0x80 | n])
        elif n < 65536:
            head += bytes([0x80 | 126]) + struct.pack('!H', n)
        else:
            head += bytes([0x80 | 127]) + struct.pack('!Q', n)
        self.sock.sendall(head + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(payload)))

    def message(self):
        """The next message the server sends (a text's JSON parsed), pings
        answered on the way; None once it closes."""
        while True:
            while len(self.buf) < 2:
                self._read_more()
            b0, b1 = self.buf[0], self.buf[1]
            n, at = b1 & 0x7F, 2
            if n == 126:
                while len(self.buf) < 4:
                    self._read_more()
                n, at = struct.unpack('!H', self.buf[2:4])[0], 4
            elif n == 127:
                while len(self.buf) < 10:
                    self._read_more()
                n, at = struct.unpack('!Q', self.buf[2:10])[0], 10
            while len(self.buf) < at + n:
                self._read_more()
            payload, self.buf = self.buf[at:at + n], self.buf[at + n:]
            opcode = b0 & 0x0F
            if opcode == 0x9:
                self._frame_out(0xA, payload)
            elif opcode == 0x8:
                return None
            elif opcode == 0x1:
                return json.loads(payload)

    def say_goodbye(self):
        try:
            self._frame_out(0x8, struct.pack('!H', 1000))
        except OSError:
            pass

    def type(self, text):
        """`text` as a message of the client's: what the console channel
        types at the VM."""
        self._frame_out(0x1, text.encode())

    def waiting(self):
        """Whether a message, or the start of one, is there to read."""
        return bool(self.buf) or self.sock.pending() > 0


def keygen(name, folder):
    os.makedirs(folder, exist_ok=True)
    key, cert = os.path.join(folder, name + '.key'), os.path.join(folder, name + '.crt')
    subprocess.run(['openssl', 'req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:prime256v1',
                    '-nodes', '-keyout', key, '-out', cert, '-days', '825', '-subj', '/CN=' + name],
                   check=True, capture_output=True)
    print('%s %s %s' % (fingerprint(pem_cert(cert)), key, cert))
    return 0
