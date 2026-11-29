// Readable error messages. Before 29 Nov 2026 FlowR wrote an expression's
// evaluation error in jaq's Debug form —
//   Error(Str([Str("cannot use "), Val(Null), Str(" as "), Str("string")]))
// — and runs recorded then still carry it. The engine now writes jaq's own words
// ("cannot use null as string"); this turns the old form into the same words
// wherever the console shows an error.

/// The text inside the parenthesis that opens at `open` (balanced, quotes respected).
function inner(s: string, open: number): [string, number] | null {
  let depth = 0, inStr = false;
  for (let i = open; i < s.length; i++) {
    const c = s[i];
    if (inStr) { if (c === '\\') i++; else if (c === '"') inStr = false; continue; }
    if (c === '"') inStr = true;
    else if (c === '(' || c === '[') depth++;
    else if (c === ')' || c === ']') { depth--; if (depth === 0) return [s.slice(open + 1, i), i + 1]; }
  }
  return null;
}

/// One jaq value in Debug form as JSON-ish text: Null → null, Str("x") → "x",
/// Num(1) / Bool(true) → 1 / true, anything else as it is.
function value(v: string): string {
  const t = v.trim();
  if (t === 'Null') return 'null';
  const m = t.match(/^(\w+)\(([\s\S]*)\)$/);
  if (!m) return t;
  if (m[1] === 'Str' || m[1] === 'String') { try { return JSON.stringify(JSON.parse(m[2])); } catch { return m[2]; } }
  return value(m[2]);
}

/// The parts of `Str([...])` / `Val(...)` as words.
function parts(body: string): string {
  const out: string[] = [];
  const re = /(Str|Val)\(/g;
  let m: RegExpExecArray | null;
  while ((m = re.exec(body))) {
    const got = inner(body, m.index + m[1].length);
    if (!got) break;
    const [content, end] = got;
    if (m[1] === 'Str') {
      const lit = content.trim();
      if (lit.startsWith('[')) out.push(parts(lit.slice(1, -1)));
      else { try { out.push(JSON.parse(lit)); } catch { out.push(lit); } }
    } else out.push(value(content));
    re.lastIndex = end;
  }
  return out.join('');
}

/// `msg` with every jaq Debug error in it written as words.
export function readableError(msg: string | null | undefined): string {
  if (!msg) return msg ?? '';
  let s = String(msg);
  const head = /(Exn\(\s*)?(Err\(\s*)?Error\(/;
  for (let m = head.exec(s); m; m = head.exec(s)) {
    const open = m.index + m[0].length - 1;
    const got = inner(s, open);
    if (!got) break;
    let [body, end] = got;
    // Close the wrappers (Exn( Err( … )) it was in.
    for (let w = (m[1] ? 1 : 0) + (m[2] ? 1 : 0); w > 0; w--) {
      while (s[end] === ' ') end++;
      if (s[end] === ')') end++;
    }
    s = s.slice(0, m.index) + parts(body.replace(/^\s*/, '')) + s.slice(end);
  }
  return s;
}
