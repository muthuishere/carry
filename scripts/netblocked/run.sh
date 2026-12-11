#!/bin/sh
# Inside the container (--network none): wrap each CLI in strace, log DNS names, run catalog-check.
set -u
: > /out/dns.txt
python3 -I /src/scripts/netblocked/dns.py &
sleep 0.5
echo "nameserver 127.0.0.1" > /etc/resolv.conf
mkdir -p /probe/bin
for t in gh aws az gcloud kubectl; do
  real=$(command -v "$t") || continue
  printf '#!/bin/sh\nexec strace -f -qq -e trace=connect,sendto,sendmsg -e signal=none -o "/out/%s.$$.log" "%s" "$@"\n' "$t" "$real" > "/probe/bin/$t"
  chmod +x "/probe/bin/$t"
done
echo "interfaces: $(ls /sys/class/net | tr '\n' ' ')"
PATH=/probe/bin:$PATH sh /src/scripts/catalog-check.sh
sleep 0.5
echo "== DNS names asked:"; sort /out/dns.txt | uniq -c
echo "== non-DNS inet calls:"; cat /out/*.log 2>/dev/null | grep -E "AF_INET" | grep -v "htons(53)" || echo none
