import type { Core, EdgeSingular, Position } from 'cytoscape';

export const MAX_NODE_BORDER_WIDTH = 5;
export const MAX_EDGE_WIDTH = 4;

const CLEARANCE = 0.1;
const EPSILON = 1e-8;
const ROUTE_STYLES = 'curve-style segment-weights segment-distances';
const LABEL_STYLES = 'text-margin-x text-margin-y';

type Bounds = { x1: number; y1: number; x2: number; y2: number };
type Obstacle = Bounds & { id: string; border: number };
type SegmentInterval = [start: number, end: number];

function expand(bounds: Bounds, amount: number): Bounds {
  return {
    x1: bounds.x1 - amount,
    y1: bounds.y1 - amount,
    x2: bounds.x2 + amount,
    y2: bounds.y2 + amount,
  };
}

function distance(a: Position, b: Position): number {
  return Math.hypot(b.x - a.x, b.y - a.y);
}

function pointAlong(a: Position, b: Position, fraction: number): Position {
  return {
    x: a.x + (b.x - a.x) * fraction,
    y: a.y + (b.y - a.y) * fraction,
  };
}

function segmentInterval(a: Position, b: Position, bounds: Bounds): SegmentInterval | undefined {
  let start = 0;
  let end = 1;
  for (const [origin, delta, low, high] of [
    [a.x, b.x - a.x, bounds.x1, bounds.x2],
    [a.y, b.y - a.y, bounds.y1, bounds.y2],
  ]) {
    if (Math.abs(delta) < EPSILON) {
      if (origin < low || origin > high) return undefined;
      continue;
    }
    const first = (low - origin) / delta;
    const last = (high - origin) / delta;
    start = Math.max(start, Math.min(first, last));
    end = Math.min(end, Math.max(first, last));
    if (start > end) return undefined;
  }
  return [start, end];
}

function containsInterior(bounds: Bounds, point: Position): boolean {
  return point.x > bounds.x1 + EPSILON && point.x < bounds.x2 - EPSILON
    && point.y > bounds.y1 + EPSILON && point.y < bounds.y2 - EPSILON;
}

function clearSegment(a: Position, b: Position, boxes: Obstacle[], from?: string, to?: string): boolean {
  return boxes.every((box) => {
    if (box.id === from || box.id === to) return true;
    const interval = segmentInterval(a, b, box);
    return !interval || !containsInterior(box, pointAlong(a, b, (interval[0] + interval[1]) / 2));
  });
}

function corners({ x1, y1, x2, y2 }: Bounds): Position[] {
  return [{ x: x1, y: y1 }, { x: x1, y: y2 }, { x: x2, y: y1 }, { x: x2, y: y2 }];
}

function createRouter(boxes: Obstacle[]) {
  let points: Position[] | undefined;
  const visibility = new Map<number, boolean>();

  return (a: Position, b: Position, from: string, to: string): Position[] | undefined => {
    if (clearSegment(a, b, boxes, from, to)) return [];
    points ??= boxes.flatMap(corners).filter((point) =>
      boxes.every((box) => !containsInterior(box, point)));
    const vertices = [...points, a, b];
    const start = points.length;
    const goal = start + 1;
    const lengths = vertices.map(() => Infinity);
    const parents = vertices.map(() => -1);
    const settled = vertices.map(() => false);
    lengths[start] = 0;

    // A* with straight-line distance as its lower bound. The corner visibility
    // cache is shared by all edges routed against this set of node bounds.
    for (;;) {
      let current = -1;
      let best = Infinity;
      for (let index = 0; index < vertices.length; index += 1) {
        if (settled[index]) continue;
        const estimate = lengths[index] + distance(vertices[index], b);
        if (estimate < best) {
          current = index;
          best = estimate;
        }
      }
      if (current < 0) return undefined;
      if (current === goal) {
        const bends: Position[] = [];
        for (let index = parents[goal]; index !== start; index = parents[index]) {
          bends.push(vertices[index]);
        }
        return bends.reverse();
      }

      settled[current] = true;
      for (let next = 0; next < vertices.length; next += 1) {
        if (settled[next] || (current === start && next === goal)) continue;
        const length = lengths[current] + distance(vertices[current], vertices[next]);
        if (length >= lengths[next]) continue;

        let reachable: boolean;
        if (current === start || next === goal) {
          reachable = clearSegment(vertices[current], vertices[next], boxes,
            current === start ? from : undefined, next === goal ? to : undefined);
        } else {
          const key = Math.min(current, next) * start + Math.max(current, next);
          reachable = visibility.get(key) ?? clearSegment(vertices[current], vertices[next], boxes);
          visibility.set(key, reachable);
        }
        if (reachable) {
          lengths[next] = length;
          parents[next] = current;
        }
      }
    }
  };
}

function applyRoute(edge: EdgeSingular, a: Position, b: Position, bends: Position[]): void {
  if (bends.length === 0) {
    edge.removeStyle(ROUTE_STYLES);
    return;
  }

  // Cytoscape positions a bend by its projection along the center-to-center
  // vector and its signed perpendicular distance from that vector.
  const length = distance(a, b);
  const ux = (b.x - a.x) / length;
  const uy = (b.y - a.y) / length;
  edge.style({
    'curve-style': 'segments',
    'segment-weights': bends.map(({ x, y }) => ((x - a.x) * ux + (y - a.y) * uy) / length).join(' '),
    'segment-distances': bends.map(({ x, y }) => (y - a.y) * ux - (x - a.x) * uy).join(' '),
  });
}

function closestClearLabelPoint(polyline: Position[], anchor: Position, blocked: Bounds[]): Position | undefined {
  let closest: Position | undefined;
  let best = Infinity;
  for (let index = 1; index < polyline.length; index += 1) {
    const a = polyline[index - 1];
    const b = polyline[index];
    const length = distance(a, b);
    if (length < EPSILON) continue;

    const intervals = blocked.flatMap((box) => {
      const interval = segmentInterval(a, b, box);
      return interval ? [interval] : [];
    }).sort((left, right) => left[0] - right[0]);

    const projection = ((anchor.x - a.x) * (b.x - a.x) + (anchor.y - a.y) * (b.y - a.y))
      / (length * length);
    let start = 0;
    for (const [gapEnd, nextStart] of [...intervals, [1, 1]]) {
      if (start < gapEnd) {
        const point = pointAlong(a, b, Math.max(start, Math.min(projection, gapEnd)));
        const cost = distance(point, anchor);
        if (cost < best) {
          closest = point;
          best = cost;
        }
      }
      start = Math.max(start, nextStart);
    }
  }
  return closest;
}

function positionNamespaceLabel(edge: EdgeSingular, obstacles: Obstacle[]): void {
  // Cytoscape can center the label at a bend, where the stroke clears the node
  // but the label box extends into it. Work with the renderer's rotated bounds.
  const label = edge.boundingBox({
    includeEdges: false, includeOverlays: false, includeUnderlays: false,
  });
  const anchor = edge.midpoint();
  const source = edge.sourceEndpoint();
  const target = edge.targetEndpoint();
  if (!anchor || !source || !target || !Number.isFinite(label.w + label.h) || label.w <= 0 || label.h <= 0) return;

  const blocked = obstacles.map((body) => expand({
    x1: body.x1 - (label.x2 - anchor.x),
    y1: body.y1 - (label.y2 - anchor.y),
    x2: body.x2 + (anchor.x - label.x1),
    y2: body.y2 + (anchor.y - label.y1),
  }, MAX_NODE_BORDER_WIDTH / 2 + CLEARANCE));
  if (blocked.some((box) => containsInterior(box, anchor))) {
    const bends = edge.style('curve-style') === 'segments' ? edge.segmentPoints() : [];
    const point = closestClearLabelPoint([source, ...bends, target], anchor, blocked);
    if (point) {
      edge.style({ 'text-margin-x': point.x - anchor.x, 'text-margin-y': point.y - anchor.y });
    }
  }

  // Cytoscape may rotate a segmented label after the bend is applied. Check
  // its final bounds and move it the minimum distance needed to clear a body.
  const paddedBodies = obstacles.map((obstacle) =>
    expand(obstacle, MAX_NODE_BORDER_WIDTH / 2 + CLEARANCE));
  for (let attempt = 0; attempt < paddedBodies.length; attempt += 1) {
    const current = edge.boundingBox({
      includeEdges: false, includeOverlays: false, includeUnderlays: false,
    });
    const body = paddedBodies.find((obstacle) => current.x1 < obstacle.x2 && current.x2 > obstacle.x1
        && current.y1 < obstacle.y2 && current.y2 > obstacle.y1);
    if (!body) break;

    const shifts = [
      { x: body.x1 - current.x2, y: 0 },
      { x: body.x2 - current.x1, y: 0 },
      { x: 0, y: body.y1 - current.y2 },
      { x: 0, y: body.y2 - current.y1 },
    ].sort((left, right) => Math.hypot(left.x, left.y) - Math.hypot(right.x, right.y));
    const shift = shifts[0];
    edge.style({
      'text-margin-x': Number.parseFloat(edge.style('text-margin-x')) + shift.x,
      'text-margin-y': Number.parseFloat(edge.style('text-margin-y')) + shift.y,
    });
  }
}

export function routeTopologyEdges(cy: Core): void {
  if (cy.edges().empty()) return;

  const obstacles = cy.nodes().map((node): Obstacle => {
    const { x, y } = node.position();
    const halfWidth = node.width() / 2;
    const halfHeight = node.height() / 2;
    return {
      id: node.id(),
      border: node.data('systemNetwork') ? 2 : 1,
      x1: x - halfWidth,
      y1: y - halfHeight,
      x2: x + halfWidth,
      y2: y + halfHeight,
    };
  }).sort((a, b) => a.id.localeCompare(b.id));

  const router = createRouter(obstacles.map((box) => ({
    ...box, ...expand(box, (MAX_NODE_BORDER_WIDTH + MAX_EDGE_WIDTH) / 2 + CLEARANCE),
  })));
  const tightRouter = createRouter(obstacles.map((box) => ({
    ...box, ...expand(box, (box.border + MAX_EDGE_WIDTH) / 2 + CLEARANCE),
  })));

  cy.batch(() => {
    cy.edges().forEach((edge) => {
      const source = edge.source();
      const target = edge.target();
      const a = source.position();
      const b = target.position();
      const bends = distance(a, b) < EPSILON ? [] : (
        router(a, b, source.id(), target.id()) ?? tightRouter(a, b, source.id(), target.id()) ?? []
      );
      applyRoute(edge, a, b, bends);
      if (edge.data('kind') === 'namespace_share') edge.removeStyle(LABEL_STYLES);
    });
  });

  cy.edges('[kind = "namespace_share"]').forEach((edge) => positionNamespaceLabel(edge, obstacles));
}
