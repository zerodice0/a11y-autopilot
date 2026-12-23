// Key presses: "Enter", "a", "Control+a", "Shift+Tab".
//
// The names are the ones the host checks before it sends a key here.

import { fail } from './errors.js';
import { send } from './session.js';

const ALT = 1;
const CONTROL = 2;
const META = 4;
const SHIFT = 8;

const MODIFIERS = {
  alt: ALT,
  option: ALT,
  control: CONTROL,
  ctrl: CONTROL,
  meta: META,
  command: META,
  cmd: META,
  shift: SHIFT,
};

const NAMED = {
  enter: { key: 'Enter', code: 'Enter', keyCode: 13, text: '\r' },
  tab: { key: 'Tab', code: 'Tab', keyCode: 9 },
  escape: { key: 'Escape', code: 'Escape', keyCode: 27 },
  backspace: { key: 'Backspace', code: 'Backspace', keyCode: 8 },
  delete: { key: 'Delete', code: 'Delete', keyCode: 46 },
  space: { key: ' ', code: 'Space', keyCode: 32, text: ' ' },
  arrowup: { key: 'ArrowUp', code: 'ArrowUp', keyCode: 38 },
  arrowdown: { key: 'ArrowDown', code: 'ArrowDown', keyCode: 40 },
  arrowleft: { key: 'ArrowLeft', code: 'ArrowLeft', keyCode: 37 },
  arrowright: { key: 'ArrowRight', code: 'ArrowRight', keyCode: 39 },
  home: { key: 'Home', code: 'Home', keyCode: 36 },
  end: { key: 'End', code: 'End', keyCode: 35 },
  pageup: { key: 'PageUp', code: 'PageUp', keyCode: 33 },
  pagedown: { key: 'PageDown', code: 'PageDown', keyCode: 34 },
  insert: { key: 'Insert', code: 'Insert', keyCode: 45 },
};
NAMED.esc = NAMED.escape;
NAMED.del = NAMED.delete;
NAMED.up = NAMED.arrowup;
NAMED.down = NAMED.arrowdown;
NAMED.left = NAMED.arrowleft;
NAMED.right = NAMED.arrowright;
for (let n = 1; n <= 12; n++) NAMED[`f${n}`] = { key: `F${n}`, code: `F${n}`, keyCode: 111 + n };

// Punctuation of a US keyboard: [code, virtual key code].
const PUNCTUATION = {
  '-': ['Minus', 189],
  '=': ['Equal', 187],
  '[': ['BracketLeft', 219],
  ']': ['BracketRight', 221],
  '\\': ['Backslash', 220],
  ';': ['Semicolon', 186],
  "'": ['Quote', 222],
  ',': ['Comma', 188],
  '.': ['Period', 190],
  '/': ['Slash', 191],
  '`': ['Backquote', 192],
};

// Editing shortcuts. Chrome does not run them for key events sent through the
// protocol unless the command is named.
const COMMANDS = { a: 'selectAll', c: 'copy', x: 'cut', v: 'paste', z: 'undo', y: 'redo' };

function characterKey(character) {
  const upper = character.toUpperCase();
  if (/^[a-z]$/i.test(character)) return { key: character, code: `Key${upper}`, keyCode: upper.charCodeAt(0), text: character };
  if (/^[0-9]$/.test(character)) return { key: character, code: `Digit${character}`, keyCode: character.charCodeAt(0), text: character };
  if (PUNCTUATION[character]) {
    const [code, keyCode] = PUNCTUATION[character];
    return { key: character, code, keyCode, text: character };
  }
  return null;
}

// "Control+Shift+a" -> {modifiers, key}, where key is the definition of the last part.
export function parseKey(spec) {
  let rest = String(spec);
  let modifiers = 0;
  for (;;) {
    const plus = rest.indexOf('+');
    const bit = plus > 0 ? MODIFIERS[rest.slice(0, plus).toLowerCase()] : undefined;
    if (bit === undefined) break;
    modifiers |= bit;
    rest = rest.slice(plus + 1);
  }
  const named = NAMED[rest.toLowerCase()];
  if (named) return { modifiers, key: named };
  const characters = [...rest];
  if (characters.length === 1) {
    return { modifiers, key: characterKey(characters[0]) || { key: characters[0], text: characters[0], literal: true } };
  }
  throw fail('invalid_params', `'${spec}' is not a key`);
}

// Whether the key types a character (as opposed to moving, deleting or running a shortcut).
export function isPrintable({ modifiers, key }) {
  return !!key.text && key.key !== 'Enter' && !(modifiers & (CONTROL | META | ALT));
}

export async function pressKey(tabId, spec) {
  const { modifiers, key } = parseKey(spec);
  // A character that is not on a US keyboard has no key code: it is typed as text.
  if (key.literal) {
    if (modifiers & (CONTROL | META | ALT)) throw fail('invalid_params', `'${spec}' has no shortcut meaning`);
    await send(tabId, 'Input.insertText', { text: key.text });
    return;
  }
  const typesText = key.text && !(modifiers & (CONTROL | META | ALT));
  const common = {
    key: key.key,
    code: key.code,
    windowsVirtualKeyCode: key.keyCode,
    nativeVirtualKeyCode: key.keyCode,
    modifiers,
  };
  const command = modifiers & (CONTROL | META) && !(modifiers & ALT) ? COMMANDS[key.key.toLowerCase()] : undefined;
  await send(tabId, 'Input.dispatchKeyEvent', {
    ...common,
    type: typesText ? 'keyDown' : 'rawKeyDown',
    ...(typesText ? { text: key.text, unmodifiedText: key.text } : {}),
    ...(command ? { commands: [command] } : {}),
  });
  await send(tabId, 'Input.dispatchKeyEvent', { ...common, type: 'keyUp' });
}
