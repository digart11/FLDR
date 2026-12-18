"""Ephemeral loopback fixture for the ignored transfer tests only."""
import asyncio, datetime, ipaddress, logging, os, sys
logging.disable(logging.CRITICAL)
secret = sys.stdin.readline().strip()
root = os.path.abspath("remote")
mode = sys.argv[1]
if mode == "Sftp":
    import asyncssh
    class Host(asyncssh.SSHServer):
        def password_auth_supported(self):
            return True
        def validate_password(self, username, password):
            return username == "fixture" and password == secret
    async def main():
        server = await asyncssh.create_server(Host, "127.0.0.1", 0,
            server_host_keys=[asyncssh.generate_private_key("ssh-ed25519")],
            sftp_factory=lambda ch: asyncssh.SFTPServer(ch, chroot=os.fsencode(root)))
        print(server.get_port(), flush=True)
        await server.wait_closed()
    asyncio.run(main())
else:
    from pyftpdlib.authorizers import DummyAuthorizer
    from pyftpdlib.handlers import FTPHandler, TLS_FTPHandler
    from pyftpdlib.servers import FTPServer
    auth = DummyAuthorizer()
    auth.add_user("fixture",secret,root,perm="elradfmwMT")
    handler = FTPHandler
    if mode == "Explicit":
        from cryptography import x509
        from cryptography.hazmat.primitives import hashes, serialization
        from cryptography.hazmat.primitives.asymmetric import rsa
        key = rsa.generate_private_key(public_exponent=65537,key_size=2048)
        name = x509.Name([x509.NameAttribute(x509.NameOID.COMMON_NAME, "loopback")])
        now = datetime.datetime.now(datetime.timezone.utc)
        cert = (x509.CertificateBuilder().subject_name(name).issuer_name(name)
            .serial_number(x509.random_serial_number()).public_key(key.public_key())
            .not_valid_before(now-datetime.timedelta(minutes=1))
            .not_valid_after(now+datetime.timedelta(hours=1))
            .add_extension(x509.SubjectAlternativeName([x509.IPAddress(ipaddress.ip_address("127.0.0.1"))]),False)
            .sign(key,hashes.SHA256()))
        with open("cert.der","wb") as f:
            f.write(cert.public_bytes(serialization.Encoding.DER))
        with open("temp.pem","wb") as f:
            f.write(key.private_bytes(serialization.Encoding.PEM,serialization.PrivateFormat.PKCS8,serialization.NoEncryption()))
            f.write(cert.public_bytes(serialization.Encoding.PEM))
        handler = TLS_FTPHandler
        handler.certfile = os.path.abspath("temp.pem")
        handler.tls_control_required = handler.tls_data_required = True
    class Fixture(handler):
        use_sendfile = False
        def ftp_REST(self,line):
            if os.path.exists("refuse"):
                self.respond("502 REST unsupported")
            else:
                super().ftp_REST(line)
    class Data(handler.dtp_handler):
        def close(self):
            # A cancelled TLS client doesn't send close_notify. Release the
            # Windows file handle even when pyftpdlib defers SSL shutdown.
            try:
                super().close()
            finally:
                if self.file_obj is not None and not self.file_obj.closed:
                    self.file_obj.close()
        def recv(self, size):
            if mode == "Ftp" and os.path.exists("drop_up") and self.tot_bytes_received >= 1024*1024:
                self.cmd_channel.close()
                self.close()
                return b""
            return super().recv(size)
        def send(self, data):
            if mode == "Ftp" and os.path.exists("drop") and self.tot_bytes_sent >= 1024*1024:
                self.cmd_channel.close()
                self.close()
                return 0
            if mode == "Ftp" and os.path.exists("slow"):
                import time
                time.sleep(0.004)
            return super().send(data)
    Fixture.dtp_handler = Data
    Fixture.authorizer = auth
    server = FTPServer(("127.0.0.1",0),Fixture)
    print(server.socket.getsockname()[1],flush=True)
    server.serve_forever()
