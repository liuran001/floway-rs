// Which rules decide a permission: random rule sets with the resolutions,
// checks and model plans the TypeScript resolver gives. Run from the root:
//   FLOWAY_TS_DIR=E:/floway node --import ./scripts/golden/ts-loader.mjs scripts/golden/access.mts [count] [seed] [file]
import { writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

import { chance, oneOf as pick, pick as below, reseed } from './translate/random.mts';

const root = process.env.FLOWAY_TS_DIR ?? resolve(import.meta.dirname, '../../floway');
const load = (path: string) => import(pathToFileURL(resolve(root, path)).href);
const { createAccessResolver, resolveEffectiveAssignments } = await load('gateway/access-control/src/resolution.ts');
const { permissionsForScope } = await load('gateway/access-control/src/types.ts');

const count = Number(process.argv[2] ?? 120);
reseed(Number(process.argv[3] ?? 41));
const int = (from: number, to: number) => from + below(to - from + 1);
const file = process.argv[4] ?? resolve(import.meta.dirname, '../../crates/gateway/access-control/tests/access.generated.json');

const upstreamId = () => pick(['u1', 'u2']);
const model = () => pick([
  { kind: 'exact', value: 'gpt-5' }, { kind: 'exact', value: 'gpt-5-mini' },
  { kind: 'regex', value: '^gpt' }, { kind: 'regex', value: 'mini$' }, { kind: 'regex', value: '^(?!gpt)' },
]);
const target = () => pick([
  () => ({ kind: 'upstreams' }), () => ({ kind: 'upstream', upstreamId: upstreamId() }),
  () => ({ kind: 'upstreamModel', upstreamId: upstreamId(), model: model() }),
  () => ({ kind: 'users' }), () => ({ kind: 'user', userId: int(1, 3) }),
  () => ({ kind: 'groups' }), () => ({ kind: 'group', groupId: pick([1, 2, 10]) }),
])();
const scopeOf = () => chance(10) ? { kind: 'self' } : target();

const record = (id: number) => {
  const scope = scopeOf();
  const permissions = permissionsForScope(scope).filter(() => chance(70));
  return {
    id,
    principal: chance(40) ? { kind: 'user', id: 1 } : { kind: 'group', id: int(1, 3) },
    scope,
    sortOrder: int(0, 3),
    values: Object.fromEntries(permissions.map((permission: string) => [
      permission, permission === 'Upstream.Edit' ? pick(['off', 'models', 'full']) : chance(50),
    ])),
    createdAt: '', updatedAt: '',
  };
};
const told = (resolution: any) => ({
  values: resolution.values,
  records: resolution.records.map((row: any) => row.id),
  decisions: resolution.decisions.map((row: any) => [row.recordId, Object.fromEntries(
    Object.entries(row.permissions).map(([permission, decision]: any) => [permission, decision.kind === 'effective' ? 0 : decision.by.id]),
  )]),
});

const cases = Array.from({ length: count }, () => {
  const records = Array.from({ length: int(0, 12) }, (_, at) => record(at + 1)).sort(() => chance(50) ? 1 : -1);
  const targetGroups = [1, 2, 10].filter(() => chance(50));
  const subjectUserId = chance(70) ? 1 : undefined;
  const evaluation = { targetGroups: new Set(targetGroups), subjectUserId };
  const resolver = createAccessResolver(records);
  const checks = Array.from({ length: 6 }, () => {
    const scope = target();
    const permission = pick(permissionsForScope(scope)) as string;
    const requirement = permission === 'Upstream.Edit' ? { permission, level: pick(['models', 'full']) } : { permission };
    const isAdmin = chance(20);
    return {
      scope, requirement, isAdmin,
      resolution: told(resolver.resolve(scope, evaluation)),
      satisfied: resolver.satisfies(scope, requirement, evaluation),
      effective: told(resolveEffectiveAssignments({ records, scope, isAdmin, ...evaluation })),
    };
  });
  const plan = Object.fromEntries(Object.entries(resolver.planModelUse(evaluation)).map(([key, value]: any) =>
    [key, typeof value === 'boolean' ? value : [...value].sort()]));
  return { records, targetGroups, subjectUserId, checks, plan };
});
writeFileSync(file, `${JSON.stringify(cases)}\n`);
console.log(`${count} rule sets`);
