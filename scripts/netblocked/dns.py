import socket, sys
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.bind(("127.0.0.1", 53))
out = open("/out/dns.txt", "a")
while True:
    d, a = s.recvfrom(4096)
    i, parts = 12, []
    while i < len(d) and d[i]:
        n = d[i]; parts.append(d[i+1:i+1+n].decode("ascii", "replace")); i += n + 1
    out.write(".".join(parts) + "\n"); out.flush()
    # NXDOMAIN reply
    r = bytearray(d[:12]); r[2] = 0x81; r[3] = 0x83
    s.sendto(bytes(r) + d[12:], a)
