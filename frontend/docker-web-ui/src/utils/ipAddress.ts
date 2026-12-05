import ipaddr from 'ipaddr.js';

export type ParsedIpAddress = ipaddr.IPv4 | ipaddr.IPv6;

/** Removes the address wrappers accepted by the Docker API display layer. */
export function stripIpAddressBrackets(value: string): string {
  return value.startsWith('[') && value.endsWith(']')
    ? value.slice(1, -1)
    : value;
}

export function unwrapIpAddress(value: string): string {
  const unwrapped = stripIpAddressBrackets(value);
  const withoutZone = unwrapped.split('%', 1)[0] ?? '';
  return withoutZone.includes(':') ? withoutZone.trim() : withoutZone;
}

function normalizeDottedIpv4(value: string): string | null {
  const match = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(value);
  if (!match) {
    return null;
  }
  const octets = match.slice(1).map(Number);
  if (octets.some((octet) => octet > 255)) {
    return null;
  }
  return octets.join('.');
}

/** Parses standard IPv4/IPv6 forms while rejecting ipaddr.js shorthand/octal IPv4. */
export function parseIpAddress(raw: string): ParsedIpAddress | null {
  const value = unwrapIpAddress(raw.trim());
  if (!value) {
    return null;
  }

  let normalized = value;
  if (value.includes(':') && value.includes('.')) {
    const lastColon = value.lastIndexOf(':');
    const embeddedIpv4 = normalizeDottedIpv4(value.slice(lastColon + 1));
    if (!embeddedIpv4) {
      return null;
    }
    const octets = embeddedIpv4.split('.').map(Number);
    const number = octets.reduce(
      (result, octet) => (result << 8) | octet,
      0,
    );
    const high = (number >>> 16).toString(16);
    const low = (number & 0xffff).toString(16);
    normalized = `${value.slice(0, lastColon + 1)}${high}:${low}`;
  } else if (!value.includes(':')) {
    const ipv4 = normalizeDottedIpv4(value);
    if (!ipv4) {
      return null;
    }
    normalized = ipv4;
  }

  try {
    const parsed = ipaddr.parse(normalized);
    if (!value.includes(':') && parsed.kind() !== 'ipv4') {
      return null;
    }
    return parsed;
  } catch {
    return null;
  }
}

function ipAddressToBigInt(address: ParsedIpAddress): bigint {
  return address
    .toByteArray()
    .reduce((value, byte) => (value << 8n) | BigInt(byte), 0n);
}

function formatIpAddress(address: ParsedIpAddress): string {
  if (address instanceof ipaddr.IPv6 && address.isIPv4MappedAddress()) {
    return `::ffff:${address.toIPv4Address().toString()}`;
  }
  return address.toString();
}

export function maskIpCidr(
  address: ParsedIpAddress,
  prefixLength: number,
): {
  start: bigint;
  end: bigint;
  canonical: string;
} {
  const cidr = `${address.toString()}/${prefixLength}`;
  const network =
    address.kind() === 'ipv4'
      ? ipaddr.IPv4.networkAddressFromCIDR(cidr)
      : ipaddr.IPv6.networkAddressFromCIDR(cidr);
  const broadcast =
    address.kind() === 'ipv4'
      ? ipaddr.IPv4.broadcastAddressFromCIDR(cidr)
      : ipaddr.IPv6.broadcastAddressFromCIDR(cidr);
  const start = ipAddressToBigInt(network);
  return {
    start,
    end: ipAddressToBigInt(broadcast),
    canonical: formatIpAddress(network),
  };
}
