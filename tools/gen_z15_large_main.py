import sys
n = int(sys.argv[1]) if len(sys.argv) > 1 else 110
out = ['fn f(a: i64, s: str) -> i64 { return a + len(s) }',
       'struct P { x: i64, y: str }',
       'fn mk(i: i64) -> P { return P { x: i, y: "p{i}" } }',
       'fn main() {', '    let mut acc = 0', '    let mut xs: [i64] = []', '    let mut names: [str] = []']
for i in range(n):
    out += [f'    let v{i} = f({i}, "s{i}")',
            f'    let p{i} = mk(v{i})',
            f'    if p{i}.x % 3 == 0 {{',
            f'        acc = acc + p{i}.x',
            f'    }} else {{',
            f'        acc = acc - 1',
            f'    }}',
            f'    xs.push(v{i})',
            f'    names.push(p{i}.y)',
            f'    let m{i} = match v{i} % 4 {{ 0 => "a", 1 => "b", _ => "c" }}',
            f'    if len(m{i}) > 5 {{ println("never") }}',
            f'    for k{i} in 0..2 {{ acc = acc + k{i} }}',
            f'    let t{i} = (v{i}, m{i})',
            f'    acc = acc + t{i}.0',
            '']
out += ['    println("{acc} {len(xs)} {len(names)}")', '}']
print('\n'.join(out))
