// Errors that travel back to the host as {code, message, detail}.

export class RelayError extends Error {
  constructor(code, message, detail) {
    super(message);
    this.name = 'RelayError';
    this.code = code;
    this.detail = detail;
  }
}

export function fail(code, message, detail) {
  return new RelayError(code, message, detail);
}

export function toWire(error) {
  if (error instanceof RelayError) {
    const wire = { code: error.code, message: error.message };
    if (error.detail !== undefined) wire.detail = error.detail;
    return wire;
  }
  return { code: 'internal_error', message: String((error && error.message) || error) };
}

// Chrome rejects with an Error whose message is often a JSON object
// ({"code":-32000,"message":"No node with given id found"}); this is the text.
export function errorText(error) {
  const raw = String((error && error.message) || error);
  try {
    const parsed = JSON.parse(raw);
    if (parsed && typeof parsed.message === 'string') return parsed.message;
  } catch {
    // Not JSON: use it as it is.
  }
  return raw;
}

// Bytes of the UTF-8 encoding of a string, without encoding it.
export function utf8Length(text) {
  let bytes = 0;
  for (let i = 0; i < text.length; i++) {
    const unit = text.charCodeAt(i);
    if (unit < 0x80) bytes += 1;
    else if (unit < 0x800) bytes += 2;
    else if (unit >= 0xd800 && unit <= 0xdbff) {
      bytes += 4;
      i++;
    } else bytes += 3;
  }
  return bytes;
}
