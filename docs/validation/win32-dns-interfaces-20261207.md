# Native Windows DNS and interface metadata — 2026-12-07

Physical Windows 11 amd64 host 192.168.2.2; pinned nightly-2026-10-16/MSVC.

Five native DNS tests passed: system namespace lookup preserves the requested address family; original TXT wire records survive UDP and TCP; NXDOMAIN preserves the original question/id and server RCODE despite nonzero native query status; timeout cancels at the original 30 ms deadline without waiting for resolver retry. Tests use self-owned servers on distinct loopback addresses at the native DNS port and do not change host DNS configuration. An ephemeral custom-server sockaddr port was rejected by DnsQueryRaw; leaving its port unspecified fixed that test setup.

GetAdaptersAddresses snapshots are copied from aligned retained SDK storage. A native test independently bound the resulting addresses on their original host interfaces. No interface name, MAC or native pointer is projected into the guest, and no host network setting changes. The existing native namespace maps those copied addresses to guest eth0.

The resolver dynamically resolves the three DNS raw-query exports from the system DNS DLL. Existing bounded DNS workers remain the blocking callers. An original Arc owns each one-shot callback context, native event and result through completion/cancellation; late completions cannot access a retired worker stack. Host namespace lookup uses GetAddrInfoW for just the requested family. Raw queries retain original transport/framing; native reply buffers are bounded and copied before DnsQueryRawResultFree.

Apple DNS tests: 12 passed in the restrictive sandbox; the sole original native socket case failed EPERM and passed when rerun outside that sandbox. Linux amd64-musl Net check passed using Clang's existing cross target. The GNU target check could not run its C shim because x86_64-linux-gnu-gcc is absent. Windows platform all-target check/Clippy passed.

This is DNS/interface subsystem validation, not complete Windows networking. Full trames-net still has 33 compile errors in its remaining Unix FD, poll, discovery and transport paths; the full Runtime session, complete WHPX engine and guest-to-WinUI launch remain pending. Previously passed Shared, Memory and Wayland suites were not repeated for these independent modules.

API contracts: [DnsQueryRaw](https://learn.microsoft.com/en-us/windows/win32/api/windns/nf-windns-dnsqueryraw), [raw request](https://learn.microsoft.com/en-us/windows/win32/api/windns/ns-windns-dns_query_raw_request), [GetAdaptersAddresses](https://learn.microsoft.com/en-us/windows/win32/api/iphlpapi/nf-iphlpapi-getadaptersaddresses).
