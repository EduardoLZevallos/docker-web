import type { Network, Topology } from '../types';
import { maskIpCidr, parseIpAddress } from './ipAddress.ts';

export type IpFamily = 'ipv4' | 'ipv6';

export type CidrRelation =
  | 'equal'
  | 'contains'
  | 'contained-by'
  | 'overlap'
  | 'adjacent'
  | 'disjoint'
  | 'different-family';

export type CidrCoverageStatus = 'complete' | 'partial' | 'invalid' | 'empty';

export interface ParsedCidr {
  family: IpFamily;
  prefixLength: number;
  start: bigint;
  end: bigint;
  canonical: string;
}

export interface NetworkCidrCoverage {
  networkId: string;
  networkName: string;
  status: CidrCoverageStatus;
  cidrs: ParsedCidr[];
  invalidSubnets: string[];
  missingSubnets: number;
  reportedConfigs: number;
}

export interface OverlapFindingSide {
  networkId: string;
  networkName: string;
  cidr: ParsedCidr;
}

export type OverlapRelation = Extract<
  CidrRelation,
  'equal' | 'contains' | 'contained-by' | 'overlap'
>;

export interface SubnetOverlapFinding {
  key: string;
  family: IpFamily;
  relation: OverlapRelation;
  left: OverlapFindingSide;
  right: OverlapFindingSide;
}

export interface SubnetOverlapAnalysis {
  findings: SubnetOverlapFinding[];
  coverages: NetworkCidrCoverage[];
  incompleteCoverages: NetworkCidrCoverage[];
  emptyCoverages: NetworkCidrCoverage[];
  totalNetworks: number;
  evaluatedNetworks: number;
  totalValidCidrs: number;
  hasIncompleteCoverage: boolean;
}


const IPV4_BITS = 32;
const IPV6_BITS = 128;

function compareText(left: string, right: string): number {
  return left < right ? -1 : left > right ? 1 : 0;
}

function compareBigInt(left: bigint, right: bigint): number {
  return left < right ? -1 : left > right ? 1 : 0;
}

export function parseCidr(
  rawValue: string | null | undefined,
): ParsedCidr | null {
  const raw = rawValue?.trim() ?? '';
  if (!raw) {
    return null;
  }

  const slashIndex = raw.indexOf('/');
  if (slashIndex <= 0 || slashIndex !== raw.lastIndexOf('/')) {
    return null;
  }

  const addressText = raw.slice(0, slashIndex).trim();
  const prefixText = raw.slice(slashIndex + 1).trim();
  if (!/^\d{1,3}$/.test(prefixText)) {
    return null;
  }

  const prefixLength = Number(prefixText);
  const address = parseIpAddress(addressText);
  if (!address) {
    return null;
  }
  const family: IpFamily = address.kind();
  const isIpv6 = family === 'ipv6';
  const bits = isIpv6 ? IPV6_BITS : IPV4_BITS;
  if (
    prefixLength < 0 ||
    prefixLength > bits
  ) {
    return null;
  }

  const { start, end, canonical } = maskIpCidr(address, prefixLength);

  return {
    family,
    prefixLength,
    start,
    end,
    canonical,
  };
}

export function formatCidr(cidr: ParsedCidr): string {
  return `${cidr.canonical}/${cidr.prefixLength}`;
}

export function classifyCidrRelation(
  left: ParsedCidr,
  right: ParsedCidr,
): CidrRelation {
  if (left.family !== right.family) {
    return 'different-family';
  }
  if (left.start === right.start && left.end === right.end) {
    return 'equal';
  }
  if (left.start <= right.start && left.end >= right.end) {
    return 'contains';
  }
  if (right.start <= left.start && right.end >= left.end) {
    return 'contained-by';
  }
  if (left.end < right.start) {
    return left.end + 1n === right.start ? 'adjacent' : 'disjoint';
  }
  if (right.end < left.start) {
    return right.end + 1n === left.start ? 'adjacent' : 'disjoint';
  }
  return 'overlap';
}

export function compareCidrs(
  left: string | null | undefined,
  right: string | null | undefined,
): CidrRelation | null {
  const leftCidr = parseCidr(left);
  const rightCidr = parseCidr(right);
  if (!leftCidr || !rightCidr) {
    return null;
  }
  return classifyCidrRelation(leftCidr, rightCidr);
}

function compareCidrsForSort(left: ParsedCidr, right: ParsedCidr): number {
  return (
    (left.family === right.family
      ? 0
      : left.family === 'ipv4'
        ? -1
        : 1) ||
    compareBigInt(left.start, right.start) ||
    left.prefixLength - right.prefixLength ||
    compareText(left.canonical, right.canonical)
  );
}

function rawSubnetEntries(network: Network): string[] {
  if (Array.isArray(network.ipam_configs)) {
    return network.ipam_configs.map((config) => config.subnet ?? '');
  }

  const legacySubnet = network.subnet?.trim() ?? '';
  return legacySubnet ? [legacySubnet] : [];
}

function buildCoverage(network: Network): NetworkCidrCoverage {
  const rawEntries = rawSubnetEntries(network);
  const cidrs: ParsedCidr[] = [];
  const invalid = new Set<string>();
  const seen = new Set<string>();
  let missingSubnets = 0;

  for (const entry of rawEntries) {
    const raw = entry.trim();
    if (!raw) {
      missingSubnets += 1;
      continue;
    }

    const cidr = parseCidr(raw);
    if (!cidr) {
      invalid.add(raw);
      continue;
    }

    const key = `${cidr.family}:${cidr.prefixLength}:${cidr.start.toString(16)}`;
    if (seen.has(key)) {
      continue;
    }
    seen.add(key);
    cidrs.push(cidr);
  }

  cidrs.sort(compareCidrsForSort);

  let status: CidrCoverageStatus;
  if (rawEntries.length === 0) {
    status = 'empty';
  } else if (cidrs.length === 0) {
    status = 'invalid';
  } else if (invalid.size > 0 || missingSubnets > 0) {
    status = 'partial';
  } else {
    status = 'complete';
  }

  return {
    networkId: network.id,
    networkName: network.name,
    status,
    cidrs,
    invalidSubnets: [...invalid].sort(compareText),
    missingSubnets,
    reportedConfigs: rawEntries.length,
  };
}

function findingKey(
  left: OverlapFindingSide,
  right: OverlapFindingSide,
): string {
  return `${left.networkId}|${formatCidr(left.cidr)}|${right.networkId}|${formatCidr(right.cidr)}`;
}

function compareFindings(
  left: SubnetOverlapFinding,
  right: SubnetOverlapFinding,
): number {
  return (
    (left.family === right.family ? 0 : left.family === 'ipv4' ? -1 : 1) ||
    compareText(left.left.networkId, right.left.networkId) ||
    compareText(left.right.networkId, right.right.networkId) ||
    compareCidrsForSort(left.left.cidr, right.left.cidr) ||
    compareCidrsForSort(left.right.cidr, right.right.cidr) ||
    compareText(left.key, right.key)
  );
}

export function analyzeSubnetOverlaps(
  topology: Pick<Topology, 'networks'>,
): SubnetOverlapAnalysis {
  const sortedNetworks = [...topology.networks].sort(
    (left, right) =>
      compareText(left.id, right.id) || compareText(left.name, right.name),
  );
  const uniqueNetworks: Network[] = [];
  const seenNetworkIds = new Set<string>();

  for (const network of sortedNetworks) {
    if (seenNetworkIds.has(network.id)) {
      continue;
    }
    seenNetworkIds.add(network.id);
    uniqueNetworks.push(network);
  }

  const coverages = uniqueNetworks.map(buildCoverage);
  const findings: SubnetOverlapFinding[] = [];

  for (let leftIndex = 0; leftIndex < coverages.length; leftIndex += 1) {
    const leftCoverage = coverages[leftIndex];
    for (
      let rightIndex = leftIndex + 1;
      rightIndex < coverages.length;
      rightIndex += 1
    ) {
      const rightCoverage = coverages[rightIndex];
      for (const leftCidr of leftCoverage.cidrs) {
        for (const rightCidr of rightCoverage.cidrs) {
          const relation = classifyCidrRelation(leftCidr, rightCidr);
          if (
            relation !== 'equal' &&
            relation !== 'contains' &&
            relation !== 'contained-by' &&
            relation !== 'overlap'
          ) {
            continue;
          }

          const left: OverlapFindingSide = {
            networkId: leftCoverage.networkId,
            networkName: leftCoverage.networkName,
            cidr: leftCidr,
          };
          const right: OverlapFindingSide = {
            networkId: rightCoverage.networkId,
            networkName: rightCoverage.networkName,
            cidr: rightCidr,
          };
          findings.push({
            key: findingKey(left, right),
            family: leftCidr.family,
            relation,
            left,
            right,
          });
        }
      }
    }
  }

  findings.sort(compareFindings);

  const incompleteCoverages = coverages.filter(
    (coverage) =>
      coverage.status === 'partial' || coverage.status === 'invalid',
  );
  const emptyCoverages = coverages.filter(
    (coverage) => coverage.status === 'empty',
  );
  const evaluatedCoverages = coverages.filter(
    (coverage) => coverage.cidrs.length > 0,
  );

  return {
    findings,
    coverages,
    incompleteCoverages,
    emptyCoverages,
    totalNetworks: coverages.length,
    evaluatedNetworks: evaluatedCoverages.length,
    totalValidCidrs: evaluatedCoverages.reduce(
      (total, coverage) => total + coverage.cidrs.length,
      0,
    ),
    hasIncompleteCoverage: incompleteCoverages.length > 0,
  };
}
