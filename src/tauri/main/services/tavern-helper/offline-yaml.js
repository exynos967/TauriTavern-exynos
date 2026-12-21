// @ts-check

export const OFFLINE_YAML_BODY = `
  // ---------------- Offline YAML 1.2 (Recursive Indentation-Aware) ----------------
  const YAML_RESERVED = new Set(['true', 'false', 'null', '~', 'yes', 'no', 'on', 'off', '.inf', '+.inf', '-.inf', '.nan']);
  const YAML_ESC = { '"': '"', '\\\\': '\\\\', '/': '/', n: '\\n', r: '\\r', t: '\\t', b: '\\b', f: '\\f', '0': '\\0', a: '\\x07', v: '\\v', e: '\\x1b', ' ': ' ' };
  const yamlDefineOwn = (obj, key, val) => Object.defineProperty(obj, key, { value: val, enumerable: true, writable: true, configurable: true });
  function isPlainYamlScalar(str) {
    if (!str || str.trim() !== str || YAML_RESERVED.has(str.toLowerCase())) return false;
    if (/^[+-]?(?:\\d+\\.?\\d*|\\.\\d+)(?:[eE][+-]?\\d+)?$/.test(str) || /^0[xXoO][0-9a-fA-F]+$/.test(str)) return false;
    if (/^[-?:,\\[\\]{}#&*!|>'"%@\`]/.test(str) || /[\\r\\n\\t]|:\\s|\\s#|:$/.test(str)) return false;
    return true;
  }
  const yamlFormatString = (str, quoteAll) => (quoteAll || !isPlainYamlScalar(str) ? JSON.stringify(str) : str);
  function yamlStringifyNode(val, indent, quoteAll) {
    if (val === null || val === undefined) return 'null';
    if (typeof val === 'boolean') return String(val);
    if (typeof val === 'number') return Number.isNaN(val) ? '.nan' : (val === Infinity ? '.inf' : (val === -Infinity ? '-.inf' : String(val)));
    if (typeof val === 'string') return yamlFormatString(val, quoteAll);
    const pad = ' '.repeat(indent);
    if (Array.isArray(val)) {
      if (val.length === 0) return '[]';
      return val.map((item) => '- ' + yamlStringifyNode(item, indent + 2, quoteAll)).join('\\n' + pad);
    }
    if (typeof val === 'object') {
      const entries = Object.entries(val).filter(([, v]) => v !== undefined);
      if (entries.length === 0) return '{}';
      return entries.map(([k, v]) => {
        const keyStr = isPlainYamlScalar(k) ? k : JSON.stringify(k);
        const isComplex = v !== null && typeof v === 'object'
          && (Array.isArray(v) ? v.length > 0 : Object.entries(v).some(([, sv]) => sv !== undefined));
        return isComplex
          ? keyStr + ':\\n' + ' '.repeat(indent + 2) + yamlStringifyNode(v, indent + 2, quoteAll)
          : keyStr + ': ' + yamlStringifyNode(v, indent + 2, quoteAll);
      }).join('\\n' + pad);
    }
    return JSON.stringify(String(val));
  }
  function yamlParsePlainScalar(raw) {
    const s = raw.trim();
    if (s === '' || s === 'null' || s === 'Null' || s === 'NULL' || s === '~') return null;
    if (s === 'true' || s === 'True' || s === 'TRUE') return true;
    if (s === 'false' || s === 'False' || s === 'FALSE') return false;
    const low = s.toLowerCase();
    if (low === '.inf' || low === '+.inf') return Infinity;
    if (low === '-.inf') return -Infinity;
    if (low === '.nan') return NaN;
    if (/^0x[0-9a-fA-F]+$/.test(s)) return Number.parseInt(s.slice(2), 16);
    if (/^0o[0-7]+$/.test(s)) return Number.parseInt(s.slice(2), 8);
    if (/^[+-]?(?:0|[1-9]\\d*)(?:\\.\\d*)?(?:[eE][+-]?\\d+)?$/.test(s) || /^[+-]?\\.\\d+(?:[eE][+-]?\\d+)?$/.test(s)) {
      const num = Number(s);
      if (Number.isFinite(num)) return num;
    }
    return s;
  }
  function yamlStripInlineComment(line) {
    let inSingle = false, inDouble = false;
    for (let i = 0; i < line.length; i += 1) {
      const c = line[i];
      if (c === '\\\\' && inDouble) { i += 1; continue; }
      if (c === "'" && !inDouble) inSingle = !inSingle;
      else if (c === '"' && !inSingle) inDouble = !inDouble;
      else if (c === '#' && !inSingle && !inDouble && (i === 0 || line[i - 1] === ' ' || line[i - 1] === '\\t')) {
        return line.slice(0, i).trimEnd();
      }
    }
    return line.trimEnd();
  }
  function yamlReadDoubleQuoted(src, start, lineNo) {
    let i = start + 1, out = '';
    while (i < src.length) {
      const c = src[i];
      if (c === '"') return { value: out, next: i + 1 };
      if (c === '\\\\') {
        i += 1;
        if (i >= src.length) throw new Error('YAML syntax error at line ' + lineNo + ': unterminated escape');
        const esc = src[i];
        if (Object.prototype.hasOwnProperty.call(YAML_ESC, esc)) { out += YAML_ESC[esc]; i += 1; continue; }
        if (esc === 'x' || esc === 'u' || esc === 'U') {
          const len = esc === 'x' ? 2 : (esc === 'u' ? 4 : 8);
          const hex = src.slice(i + 1, i + 1 + len);
          if (hex.length !== len || !/^[0-9a-fA-F]+$/.test(hex)) {
            throw new Error('YAML syntax error at line ' + lineNo + ': invalid unicode escape');
          }
          out += String.fromCodePoint(Number.parseInt(hex, 16));
          i += 1 + len;
          continue;
        }
        throw new Error('YAML syntax error at line ' + lineNo + ': unknown escape \\\\' + esc);
      }
      out += c;
      i += 1;
    }
    throw new Error('YAML syntax error at line ' + lineNo + ': unterminated double-quoted string');
  }
  function yamlReadSingleQuoted(src, start, lineNo) {
    let i = start + 1, out = '';
    while (i < src.length) {
      if (src[i] === "'") {
        if (src[i + 1] === "'") { out += "'"; i += 2; continue; }
        return { value: out, next: i + 1 };
      }
      out += src[i++];
    }
    throw new Error('YAML syntax error at line ' + lineNo + ': unterminated single-quoted string');
  }
  function yamlSplitMappingEntry(text, lineNo) {
    let inSingle = false, inDouble = false, flowDepth = 0;
    for (let i = 0; i < text.length; i += 1) {
      const c = text[i];
      if (c === '\\\\' && inDouble) { i += 1; continue; }
      if (c === "'" && !inDouble) inSingle = !inSingle;
      else if (c === '"' && !inSingle) inDouble = !inDouble;
      else if (!inSingle && !inDouble) {
        if (c === '[' || c === '{') flowDepth += 1;
        else if (c === ']' || c === '}') flowDepth = Math.max(0, flowDepth - 1);
        else if (c === ':' && flowDepth === 0 && (i + 1 === text.length || text[i + 1] === ' ' || text[i + 1] === '\\t')) {
          const rawKey = text.slice(0, i).trim();
          let key = rawKey;
          if (rawKey.startsWith('"') || rawKey.startsWith("'")) {
            const parsed = rawKey[0] === '"' ? yamlReadDoubleQuoted(rawKey, 0, lineNo) : yamlReadSingleQuoted(rawKey, 0, lineNo);
            if (rawKey.slice(parsed.next).trim() !== '') {
              throw new Error('YAML syntax error at line ' + lineNo + ': invalid characters after quoted key');
            }
            key = parsed.value;
          }
          return { key, rest: text.slice(i + 1).trim() };
        }
      }
    }
    return null;
  }
  function yamlCountNewlines(str, end) {
    let count = 0;
    for (let i = 0; i < end && i < str.length; i += 1) {
      if (str[i] === '\\n') count += 1;
    }
    return count;
  }
  function yamlParseFlow(src, lineNo) {
    let idx = 0;
    const len = src.length;
    const skipWs = () => { while (idx < len && (src[idx] === ' ' || src[idx] === '\\t' || src[idx] === '\\n')) idx += 1; };
    function parseValue(stopOnColon) {
      skipWs();
      if (idx >= len) throw new Error('YAML syntax error at line ' + lineNo + ': unexpected end of flow value');
      const ch = src[idx];
      if (ch === '[') {
        idx += 1;
        const arr = [];
        skipWs();
        if (idx < len && src[idx] === ']') { idx += 1; return arr; }
        while (idx < len) {
          arr.push(parseValue(false));
          skipWs();
          if (src[idx] === ',') {
            idx += 1;
            skipWs();
            if (src[idx] === ']') { idx += 1; return arr; }
          } else if (src[idx] === ']') {
            idx += 1;
            return arr;
          } else {
            throw new Error('YAML syntax error at line ' + lineNo + ': expected "," or "]" in flow sequence');
          }
        }
        throw new Error('YAML syntax error at line ' + lineNo + ': unclosed flow sequence "["');
      }
      if (ch === '{') {
        idx += 1;
        const obj = {};
        const seenKeys = new Set();
        skipWs();
        if (idx < len && src[idx] === '}') { idx += 1; return obj; }
        while (idx < len) {
          skipWs();
          const keyLineNo = lineNo + yamlCountNewlines(src, idx);
          const rawKey = parseValue(true);
          const key = rawKey === null ? 'null' : String(rawKey);
          if (seenKeys.has(key)) {
            throw new Error('Duplicate YAML mapping key ' + JSON.stringify(key) + ' at line ' + keyLineNo);
          }
          seenKeys.add(key);
          skipWs();
          if (src[idx] !== ':') throw new Error('YAML syntax error at line ' + keyLineNo + ': expected ":" in flow mapping');
          idx += 1;
          skipWs();
          const val = idx < len && src[idx] !== ',' && src[idx] !== '}' ? parseValue(false) : null;
          yamlDefineOwn(obj, key, val);
          skipWs();
          if (src[idx] === ',') {
            idx += 1;
            skipWs();
            if (src[idx] === '}') { idx += 1; return obj; }
          } else if (src[idx] === '}') {
            idx += 1;
            return obj;
          } else {
            throw new Error('YAML syntax error at line ' + lineNo + ': expected "," or "}" in flow mapping');
          }
        }
        throw new Error('YAML syntax error at line ' + lineNo + ': unclosed flow mapping "{"');
      }
      if (ch === '"' || ch === "'") {
        const res = ch === '"' ? yamlReadDoubleQuoted(src, idx, lineNo) : yamlReadSingleQuoted(src, idx, lineNo);
        idx = res.next;
        return res.value;
      }
      const start = idx;
      while (idx < len) {
        const c = src[idx];
        if (c === ',' || c === ']' || c === '}') break;
        if (stopOnColon && c === ':') break;
        if (c === ':' && (idx + 1 >= len || src[idx + 1] === ' ' || src[idx + 1] === '\\t')) break;
        idx += 1;
      }
      const raw = src.slice(start, idx).trim();
      if (!raw) throw new Error('YAML syntax error at line ' + lineNo + ': empty flow scalar');
      return yamlParsePlainScalar(raw);
    }
    const val = parseValue(false);
    skipWs();
    if (idx < len) throw new Error('YAML syntax error at line ' + lineNo + ': unexpected trailing token "' + src.slice(idx).trim() + '"');
    return val;
  }
  function yamlFlowBalance(text) {
    let inSingle = false, inDouble = false, depth = 0;
    for (let i = 0; i < text.length; i += 1) {
      const c = text[i];
      if (c === '\\\\' && inDouble) { i += 1; continue; }
      if (c === "'" && !inDouble) inSingle = !inSingle;
      else if (c === '"' && !inSingle) inDouble = !inDouble;
      else if (!inSingle && !inDouble) {
        if (c === '[' || c === '{') depth += 1;
        else if (c === ']' || c === '}') depth -= 1;
      }
    }
    return { depth, unclosedQuote: inSingle || inDouble };
  }
  function yamlParse(input) {
    const rawLines = String(input ?? '').replace(/\\r\\n?/g, '\\n').split('\\n');
    let pos = 0;
    const isSeqItem = (text) => text === '-' || text.startsWith('- ') || text.startsWith('-\\t');
    function getLineInfo(i) {
      const cleaned = yamlStripInlineComment(rawLines[i]);
      let indent = 0;
      while (indent < cleaned.length && cleaned[indent] === ' ') indent += 1;
      if (indent < cleaned.length && cleaned[indent] === '\\t') {
        throw new Error('YAML indentation error at line ' + (i + 1) + ': tabs are not allowed for indentation');
      }
      return { indent, text: cleaned.slice(indent), lineNo: i + 1 };
    }
    function skipIgnorable() {
      while (pos < rawLines.length && !yamlStripInlineComment(rawLines[pos]).trim()) pos += 1;
    }
    function parseBlockScalar(header, parentIndent, lineNo) {
      const m = /^([|>])(?:([+-])([1-9])?|([1-9])([+-])?)?$/.exec(header.trim());
      if (!m) throw new Error('YAML syntax error at line ' + lineNo + ': invalid block scalar header "' + header + '"');
      const style = m[1], chomp = m[2] || m[5] || '', explicit = m[3] || m[4] ? Number(m[3] || m[4]) : 0;
      let contentIndent = explicit > 0 ? parentIndent + explicit : -1;
      const collected = [];
      while (pos < rawLines.length) {
        const line = rawLines[pos];
        if (line.trim() === '') { collected.push({ blank: true, text: '' }); pos += 1; continue; }
        let ind = 0;
        while (ind < line.length && line[ind] === ' ') ind += 1;
        if (ind <= parentIndent) break;
        if (contentIndent === -1) contentIndent = ind;
        if (ind < contentIndent) break;
        collected.push({ blank: false, text: line.slice(contentIndent), extraIndent: ind > contentIndent });
        pos += 1;
      }
      let trailingBlanks = 0;
      while (collected.length > 0 && collected[collected.length - 1].blank) { collected.pop(); trailingBlanks += 1; }
      if (collected.length === 0) return chomp === '+' ? '\\n'.repeat(trailingBlanks) : '';
      let out = style === '|' ? collected.map((l) => l.text).join('\\n') : '';
      if (style === '>') {
        for (let i = 0; i < collected.length; i += 1) {
          const cur = collected[i];
          if (i === 0) { out += cur.text; continue; }
          const prev = collected[i - 1];
          if (cur.blank) out += '\\n';
          else if (prev.blank) out += cur.text;
          else out += (prev.extraIndent || cur.extraIndent ? '\\n' : ' ') + cur.text;
        }
      }
      return chomp === '-' ? out : (chomp === '+' ? out + '\\n' + '\\n'.repeat(trailingBlanks) : out + '\\n');
    }
    function parseScalarOrFlow(text, lineNo) {
      if (text.startsWith('[') || text.startsWith('{')) {
        let buf = text, bal = yamlFlowBalance(buf);
        while (bal.depth > 0 && pos < rawLines.length) {
          buf += '\\n' + yamlStripInlineComment(rawLines[pos++]);
          bal = yamlFlowBalance(buf);
        }
        if (bal.depth !== 0 || bal.unclosedQuote) throw new Error('YAML syntax error at line ' + lineNo + ': unclosed flow collection');
        return yamlParseFlow(buf, lineNo);
      }
      return text.startsWith('"') || text.startsWith("'") ? yamlParseFlow(text, lineNo) : yamlParsePlainScalar(text);
    }
    function parseMappingValue(rest, mapIndent, lineNo) {
      if (rest === '') {
        skipIgnorable();
        if (pos >= rawLines.length) return null;
        const next = getLineInfo(pos);
        if (next.indent > mapIndent) return parseBlock(next.indent);
        if (next.indent === mapIndent && isSeqItem(next.text)) return parseSequence(mapIndent);
        return null;
      }
      return rest[0] === '|' || rest[0] === '>' ? parseBlockScalar(rest, mapIndent, lineNo) : parseScalarOrFlow(rest, lineNo);
    }
    function parseMapping(mapIndent, firstKv, firstLineNo) {
      const obj = {};
      const seenKeys = new Set();
      if (firstKv) {
        seenKeys.add(firstKv.key);
        yamlDefineOwn(obj, firstKv.key, parseMappingValue(firstKv.rest, mapIndent, firstLineNo));
      }
      while (true) {
        skipIgnorable();
        if (pos >= rawLines.length) break;
        const cur = getLineInfo(pos);
        if (cur.indent < mapIndent) break;
        if (cur.indent > mapIndent) throw new Error('YAML indentation error at line ' + cur.lineNo + ': unexpected indentation');
        if (cur.text === '---' || cur.text === '...') break;
        const kv = yamlSplitMappingEntry(cur.text, cur.lineNo);
        if (!kv) throw new Error('YAML syntax error at line ' + cur.lineNo + ': expected mapping key ":"');
        if (seenKeys.has(kv.key)) {
          throw new Error('Duplicate YAML mapping key ' + JSON.stringify(kv.key) + ' at line ' + cur.lineNo);
        }
        seenKeys.add(kv.key);
        pos += 1;
        yamlDefineOwn(obj, kv.key, parseMappingValue(kv.rest, mapIndent, cur.lineNo));
      }
      return obj;
    }
    function parseInlineItem(itemText, itemCol, parentIndent, lineNo) {
      if (isSeqItem(itemText)) return parseSequence(itemCol, itemText, lineNo);
      if (itemText[0] === '|' || itemText[0] === '>') return parseBlockScalar(itemText, parentIndent, lineNo);
      const kv = yamlSplitMappingEntry(itemText, lineNo);
      return kv ? parseMapping(itemCol, kv, lineNo) : parseScalarOrFlow(itemText, lineNo);
    }
    function parseSequence(seqIndent, inlineFirstText, inlineLineNo) {
      const arr = [];
      let pendingInline = inlineFirstText, pendingLineNo = inlineLineNo;
      while (true) {
        let itemRaw, lineNo;
        if (pendingInline !== undefined) {
          itemRaw = pendingInline;
          lineNo = pendingLineNo;
          pendingInline = undefined;
        } else {
          skipIgnorable();
          if (pos >= rawLines.length) break;
          const cur = getLineInfo(pos);
          if (cur.indent < seqIndent) break;
          if (cur.indent > seqIndent) throw new Error('YAML indentation error at line ' + cur.lineNo + ': unexpected indentation in sequence');
          if (!isSeqItem(cur.text)) break;
          itemRaw = cur.text;
          lineNo = cur.lineNo;
          pos += 1;
        }
        const afterDash = itemRaw.slice(1);
        if (afterDash.trim() === '') {
          skipIgnorable();
          const next = pos < rawLines.length ? getLineInfo(pos) : null;
          arr.push(next && next.indent > seqIndent ? parseBlock(next.indent) : null);
        } else {
          const itemCol = seqIndent + 1 + (afterDash.length - afterDash.trimStart().length);
          arr.push(parseInlineItem(afterDash.trimStart(), itemCol, seqIndent, lineNo));
        }
      }
      return arr;
    }
    function parseBlock(minIndent) {
      skipIgnorable();
      if (pos >= rawLines.length) return null;
      const cur = getLineInfo(pos);
      if (cur.indent < minIndent) return null;
      if (isSeqItem(cur.text)) return parseSequence(cur.indent);
      if (cur.text[0] === '|' || cur.text[0] === '>') { pos += 1; return parseBlockScalar(cur.text, cur.indent, cur.lineNo); }
      if (yamlSplitMappingEntry(cur.text, cur.lineNo)) return parseMapping(cur.indent);
      pos += 1;
      return parseScalarOrFlow(cur.text, cur.lineNo);
    }
    skipIgnorable();
    if (pos >= rawLines.length) return null;
    if (getLineInfo(pos).indent === 0 && getLineInfo(pos).text === '---') {
      pos += 1;
      skipIgnorable();
      if (pos >= rawLines.length) return null;
    }
    const rootInfo = getLineInfo(pos);
    if (rootInfo.indent === 0 && rootInfo.text === '...') return null;
    const result = parseBlock(rootInfo.indent);
    skipIgnorable();
    if (pos < rawLines.length && getLineInfo(pos).indent === 0 && getLineInfo(pos).text === '...') {
      pos += 1;
      skipIgnorable();
    }
    if (pos < rawLines.length) {
      const stray = getLineInfo(pos);
      throw new Error('Malformed YAML: unconsumed content at line ' + stray.lineNo + ': ' + stray.text);
    }
    return result;
  }
  const YAML = Object.freeze({
    parse: yamlParse,
    stringify: (val, opts) => yamlStringifyNode(val, 0, Boolean(opts && opts.defaultStringType === 'QUOTE_DOUBLE')) + '\\n',
  });
`;
