import { appendFile, readdir, readFile, writeFile } from 'node:fs/promises';
import { resolve, relative, sep } from 'node:path';
import v8ToIstanbul from 'v8-to-istanbul';

const root = process.cwd();
const rawDir = resolve(process.env.E2E_COVERAGE_RAW_DIR ?? 'coverage/raw');
const outputDir = resolve('coverage');
const minimum = Number(process.env.E2E_COVERAGE_MIN ?? '0');
if (!Number.isFinite(minimum) || minimum < 0 || minimum > 100) {
  throw new Error('E2E_COVERAGE_MIN must be a number between 0 and 100');
}
const rawFiles = (await readdir(rawDir)).filter((file) => file.endsWith('.json'));
if (rawFiles.length === 0) throw new Error(`No browser coverage captures found in ${rawDir}`);

const aggregate = new Map();
for (const file of rawFiles) {
  const records = JSON.parse(await readFile(resolve(rawDir, file), 'utf8'));
  for (const record of records) {
    if (!record.url || !record.url.includes('/assets/')) continue;
    const url = new URL(record.url);
    const jsPath = resolve(root, 'dist', url.pathname.replace(/^\//, ''));
    let source;
    try {
      source = await readFile(jsPath, 'utf8');
    } catch {
      continue;
    }
    const converter = v8ToIstanbul(jsPath, 0, { source });
    await converter.load();
    converter.applyCoverage(record.functions);
    const result = converter.toIstanbul();
    for (const [path, coverage] of Object.entries(result)) {
      const normalized = path.split(sep).join('/');
      if (!normalized.includes('/src/') || normalized.includes('/src/e2e/')) continue;
      const prior = aggregate.get(path);
      if (!prior) aggregate.set(path, coverage);
      else {
        for (const [id, statement] of Object.entries(coverage.s)) {
          prior.s[id] = Math.max(prior.s[id] ?? 0, statement);
        }
        for (const [id, fn] of Object.entries(coverage.f)) {
          prior.f[id] = Math.max(prior.f[id] ?? 0, fn);
        }
        for (const [id, branch] of Object.entries(coverage.b)) {
          prior.b[id] = branch.map((count, index) => Math.max(prior.b[id]?.[index] ?? 0, count));
        }
      }
    }
  }
}
if (aggregate.size === 0) throw new Error('Coverage captures did not map to production src files');
async function productionSources(directory) {
  const entries = await readdir(directory, { withFileTypes: true });
  const paths = [];
  for (const entry of entries) {
    if (entry.name === 'e2e') continue;
    const path = resolve(directory, entry.name);
    if (entry.isDirectory()) paths.push(...await productionSources(path));
    else if (/\.tsx?$/.test(entry.name) && !/\.d\.ts$/.test(entry.name) && entry.name !== 'types.ts') paths.push(path);
  }
  return paths;
}
const expectedSources = await productionSources(resolve(root, 'src'));
const missingSources = expectedSources.filter((path) => !aggregate.has(path));
if (missingSources.length > 0) {
  throw new Error(`Coverage omitted production source files: ${missingSources.map((path) => relative(root, path)).join(', ')}`);
}
const lineCounts = (file) => {
  const lines = new Map();
  for (const [id, range] of Object.entries(file.statementMap)) {
    for (let line = range.start.line; line <= range.end.line; line += 1) {
      lines.set(line, Math.max(lines.get(line) ?? 0, file.s[id]));
    }
  }
  return lines;
};
const fileLines = [...aggregate].map(([path, coverage]) => [path, lineCounts(coverage)]);
const total = fileLines.reduce((sum, [, lines]) => sum + lines.size, 0);
const covered = fileLines.reduce((sum, [, lines]) => sum + [...lines.values()].filter((count) => count > 0).length, 0);
if (total === 0) throw new Error('Mapped source coverage contains no executable statements');
const percent = (covered / total) * 100;
const summary = {
  metric: 'line',
  covered,
  total,
  percent,
  minimum,
  files: fileLines.map(([path, lines]) => ({
    path: relative(root, path).split(sep).join('/'),
    covered: [...lines.values()].filter((count) => count > 0).length,
    total: lines.size,
  })),
};
await writeFile(resolve(outputDir, 'coverage-final.json'), `${JSON.stringify(Object.fromEntries(aggregate), null, 2)}\n`);
await writeFile(resolve(outputDir, 'e2e-summary.json'), `${JSON.stringify(summary, null, 2)}\n`);
const message = `Browser E2E source line coverage: ${covered}/${total} (${percent.toFixed(2)}%; minimum ${minimum}%)`;
console.log(message);
if (process.env.GITHUB_STEP_SUMMARY) await appendFile(process.env.GITHUB_STEP_SUMMARY, `${message}\n`);
if (covered * 100 < total * minimum) throw new Error(`E2E source line coverage ${percent}% is below ${minimum}%`);
