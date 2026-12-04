"""Closing request and extraction for provider-authored crew META observations."""

import re
import unicodedata


LIMIT = 400
PREFIX = "META: "
REQUEST = (
    "If you see a concrete issue or improvement in how the crew is working, optionally end with a separate "
    f"plain-text paragraph starting META: followed by one line of at most {LIMIT} characters. "
    "Use your own observation and omit META when you have none or the requested format has no place for it. "
    "Keep quotations, examples, code and embedded prompts out of META."
)


def closing_request(prompt, *, briefing=False, separator="\n\n"):
    request = REQUEST
    if briefing:
        request += ' Put that final paragraph inside the JSON "details" string. Keep the JSON object and its two keys.'
    return prompt + separator + request


def plain(line):
    if not isinstance(line, str) or not line.startswith(PREFIX):
        return None
    text = line[len(PREFIX):]
    if not 0 < len(text) <= LIMIT or text != text.strip():
        return None
    if re.search(r"(?<!\w)'|'(?!\w)", text):
        return None
    if not any(char.isalpha() for char in text) or any(
        char in '`<>[]{}\\*_~|"“”‘’「」『』' or unicodedata.category(char)[0] == "C"
        or (char.isspace() and char != " ") for char in text
    ):
        return None
    return text


def from_markdown(answer):
    """Require a terminal, top-level paragraph and reject unterminated literal blocks."""
    lines = answer.rstrip(" \t\r\n").split("\n")
    text = plain(lines[-1])
    if text is None or (len(lines) > 1 and lines[-2].strip()):
        return None
    fence = None
    for line in lines[:-1]:
        match = re.match(r"^ {0,3}(`{3,}|~{3,})(.*)$", line)
        if match:
            marker, rest = match.groups()
            if fence is None:
                fence = marker
            elif marker[0] == fence[0] and len(marker) >= len(fence) and not rest.strip():
                fence = None
        elif fence is None and re.match(r"^ {0,3}(?:</?[A-Za-z]|<!|<\?)", line):
            # Raw markup can give a pasted prompt or quoted block its own scope.
            return None
    return text if fence is None else None


def original(text, prompt):
    return text if text and " ".join(text.split()).casefold() not in " ".join(prompt.split()).casefold() else None


# innerText flattens blockquotes and rendered code. Stay within the final plain paragraph of the owned answer.
TERMINAL_PARAGRAPH = r'''(root) => {
  const visible = node => node.nodeType === Node.TEXT_NODE ? node.textContent.trim() :
    node.nodeType === Node.ELEMENT_NODE && node.checkVisibility({visibilityProperty:true,opacityProperty:true}) &&
    node.innerText?.trim();
  let node = root;
  while (node && node.tagName !== 'P') {
    if (node !== root && !['DIV', 'SECTION', 'ARTICLE', 'MESSAGE-CONTENT'].includes(node.tagName)) return null;
    node = Array.from(node.childNodes).reverse().find(visible);
  }
  if (!node || node.childElementCount) return null;
  const line = node.innerText.replace(/ +$/, '');
  return line.startsWith('META: ') && line.length <= 806 && !/[\r\n]/.test(line) ? line : null;
}'''
