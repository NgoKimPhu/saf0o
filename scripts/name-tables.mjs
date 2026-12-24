// Writes the ENSIP-15 tables of `core/src/names.rs`, and test names with the answers of the reference library.
// Usage: node scripts/name-tables.mjs <folder of @adraffy/ens-normalize>
import { readFileSync, writeFileSync } from 'node:fs'
import path from 'node:path'

const source = readFileSync(path.join(process.argv[2], 'dist/index.mjs'), 'utf8')
const load = (text) => import('data:text/javascript;base64,' + Buffer.from(text).toString('base64'))
const names = 'MAPPED, IGNORED, CM, NSM, GROUPS, WHOLE_MAP, VALID, EMOJI_LIST, FENCED, NSM_MAX'
const t = await load(`${source}\ninit(); export const tables = { ${names} }`)
const { MAPPED, IGNORED, CM, NSM, GROUPS, WHOLE_MAP, VALID, EMOJI_LIST, FENCED, NSM_MAX } = t.tables
if (NSM_MAX !== 4) throw new Error('names.rs expects 4')

const hex = (value) => value.toString(16)
/** `a-b` ranges, each start relative to the end before. */
const set = (values) => {
  const sorted = [...values].sort((a, b) => a - b)
  const ranges = []
  for (const value of sorted) {
    const last = ranges.at(-1)
    if (last && last[1] + 1 === value) last[1] = value
    else ranges.push([value, value])
  }
  let before = 0
  return ranges.map(([a, b]) => {
    const text = hex(a - before) + (b > a ? `-${hex(b - a)}` : '')
    before = b
    return text
  }).join(' ')
}
const unique = [...WHOLE_MAP].filter(([, whole]) => whole === 1).map(([cp]) => cp)
const shared = [...WHOLE_MAP].filter(([, whole]) => whole !== 1)
const lines = [
  ['ignored', set(IGNORED)], ['marks', set(CM)], ['nonspacing', set(NSM)], ['valid', set(VALID)], ['unique', set(unique)],
  ['fenced', set(FENCED.keys())],
  ['mapped', [...MAPPED].map(([from, to]) => [from, ...to].map(hex).join('.')).join(' ')],
  ['emoji', EMOJI_LIST.map((cps) => cps.map(hex).join('.')).join(' ')],
  ...GROUPS.map((group) => [group.M ? 'group' : 'group-any-marks', set([...group.P, ...group.Q])]),
  ['alike', shared.map(([cp, whole]) => [cp, ...[...whole.M.get(cp)].map((group) => GROUPS.indexOf(group))].map(hex).join('.')).join(' ')]
]
writeFileSync('core/src/names.txt', lines.map((line) => line.join(' ') + '\n').join(''))

// The same names on every run.
let seed = 1
const random = (n) => (seed = (seed * 48271) % 2147483647) % n
const pick = (list) => list[random(list.length)]
const groups = GROUPS.map((group) => [...group.P, ...group.Q])
const [valid, mapped, ignored, marks] = [VALID, MAPPED.keys(), IGNORED, NSM].map((set) => [...set])
const text = (cps) => String.fromCodePoint(...cps)
const samples = ['Ａlice', 'Ni\u200dck', 'faß', 'раураl', 'ерес', 'ΞΞ', 'éclair', 'e\u0301clair', 'xn--ls8h', 'a_b', '__a', "a’b", "a’’b", '’a', '🏴‍☠️', '👨‍👩‍👧', '1️⃣', '1⃣', '½', '한글', '\u1112\u1161\u11ab', 'नि', 'a\u0300\u0301\u0302\u0303\u0304', '0x', '']
for (const cps of groups) for (let i = 0; i < 12; i++) samples.push(text(Array.from({ length: 1 + random(4) }, () => pick(cps))))
for (let i = 0; i < 900; i++) {
  const group = pick(groups)
  const part = () => pick([() => [pick(group)], () => [pick(group)], () => [pick(group)], () => [pick(mapped)], () => [pick(ignored)], () => [pick(marks)], () => pick(EMOJI_LIST), () => [pick(valid)], () => [random(0x3000)]])()
  samples.push(text(Array.from({ length: 1 + random(4) }, part).flat()))
}
const answer = (name) => { try { return t.ens_normalize(name) } catch { return null } }
const clean = [...new Set(samples)].filter((name) => name.isWellFormed() && !name.includes('.') && name)
// Every valid character alone, as one number: how many are normal by themselves.
writeFileSync('core/tests/fixtures/ens-names.json', JSON.stringify(clean.map((name) => [name, answer(name)])) + '\n')
console.log(clean.length, 'names,', clean.filter((name) => answer(name) !== null).length, 'valid')
