# Windows family-specific DNS negatives — 2026-12-07

Ordinary Alpine `apk update` exposed an incorrect synthetic NXDOMAIN. Windows
`GetAddrInfoW(AF_INET6)` returned `WSAHOST_NOT_FOUND` (11001) for an A-only host,
while its A lookup succeeded. A direct `DnsQuery_W(AAAA)` on the same machine
returned `DNS_INFO_NO_RECORDS` (9501). An absent address family does not establish
that the entire name is nonexistent; musl discarded the usable A response when
the companion AAAA reply incorrectly claimed NXDOMAIN.

Successful address lookups retain the original host namespace-provider path.
`WSANO_DATA` becomes an empty successful answer. Ambiguous 11001 now falls back
to the existing bounded raw Windows DNS API with the **same original question
and family**. Native NODATA and actual NXDOMAIN keep distinct statuses. There is
no unrelated-family query and no new resolver worker.

## Evidence

- Before: guest `nslookup` printed an NXDOMAIN alongside the valid IPv4 address;
  `apk update` reported DNS lookup errors.
- After: guest `nslookup` succeeded through both Runtime resolver addresses.
  Native Alpine BusyBox HTTP and HTTPS each downloaded the complete 500,604-byte
  official main index (about 0.82 and 1.26 seconds in these observed runs).
- Windows and Apple selected all-target Net Clippy passed with
  `--no-deps -- -D warnings`; Linux x86_64-musl Net all-target check passed.
- Windows API status semantics were checked against Microsoft GetAddrInfoW and
  system-error documentation, and measured with both native APIs on the machine.

The subsequent large-index allocation cost in WHPX is separate pending work.
This DNS fix and successful HTTPS download do not claim package installation
or GUI acceptance.
