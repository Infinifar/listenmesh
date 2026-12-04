"""Standalone Postcard subset used by the LMP v0 conformance example."""

import re


MAX_SAFE_JSON_INTEGER = (1 << 53) - 1
WIDTHS = {"u8": 8, "u16": 16, "u32": 32, "u64": 64}
EXTENSION_NAME = re.compile(r"x(?:\.[a-z0-9_-]+){2,}")


class WireError(ValueError):
    """An envelope could not be read or written."""

    def __init__(self, reason):
        super().__init__(reason)
        self.reason = reason


def write_uint(output, number, bits):
    if isinstance(number, str) and number.isascii() and number.isdecimal():
        number = int(number)
    if type(number) is not int or not 0 <= number < (1 << bits):
        raise WireError("malformed")
    if bits != 8:
        while number >= 128:
            output.append((number & 127) | 128)
            number >>= 7
    output.append(number)


class Reader:
    def __init__(self, data):
        self.data = data
        self.offset = 0

    def byte(self):
        if self.offset == len(self.data):
            raise WireError("malformed")
        value = self.data[self.offset]
        self.offset += 1
        return value

    def take(self, size):
        end = self.offset + size
        if end > len(self.data):
            raise WireError("malformed")
        value = self.data[self.offset:end]
        self.offset = end
        return value

    def uint(self, bits):
        if bits == 8:
            return self.byte()
        value = 0
        for shift in range(0, bits, 7):
            byte = self.byte()
            value |= (byte & 127) << shift
            if byte < 128 and value < (1 << bits):
                return value
        raise WireError("malformed")

    def flag(self):
        value = self.byte()
        if value > 1:
            raise WireError("malformed")
        return bool(value)


class Codec:
    def __init__(self, schema):
        self.schema = schema

    def _resolve(self, layout, body):
        if layout == "$body":
            return body
        return layout

    def _check_envelope(self, envelope):
        if envelope["ver"] != self.schema["wire_version"]:
            raise WireError("unsupported_version")
        body = envelope["body"]
        if "Extension" in body:
            name = body["Extension"]["name"]
            if len(name) > self.schema["max_extension_name_bytes"] or not EXTENSION_NAME.fullmatch(name):
                raise WireError("invalid_extension_name")

    def encode(self, direction, envelope):
        self._check_envelope(envelope)
        output = bytearray()
        self._encode(self.schema["envelope"], self.schema["directions"][direction], envelope, output)
        if len(output) > self.schema["max_envelope_bytes"]:
            raise WireError("too_large")
        return bytes(output)

    def decode(self, direction, data):
        if len(data) > self.schema["max_envelope_bytes"]:
            raise WireError("too_large")
        reader = Reader(data)
        if reader.uint(16) != self.schema["wire_version"]:
            raise WireError("unsupported_version")
        reader.offset = 0
        value = self._decode(self.schema["envelope"], self.schema["directions"][direction], reader)
        if reader.offset != len(data):
            raise WireError("trailing_bytes")
        self._check_envelope(value)
        return value

    def _encode(self, layout, body, value, output):
        layout = self._resolve(layout, body)
        if isinstance(layout, str):
            if layout in WIDTHS:
                write_uint(output, value, WIDTHS[layout])
            elif layout == "bool":
                if type(value) is not bool:
                    raise WireError("malformed")
                output.append(value)
            elif layout == "string":
                data = value.encode("utf-8")
                write_uint(output, len(data), 32)
                output.extend(data)
            else:
                self._encode(self.schema["types"][layout], body, value, output)
        elif "fields" in layout:
            for name, field in layout["fields"]:
                self._encode(field, body, value[name], output)
        elif "variants" in layout:
            variant, payload = (value, None) if isinstance(value, str) else next(iter(value.items()))
            for tag, (name, fields) in enumerate(layout["variants"]):
                if name == variant:
                    write_uint(output, tag, 32)
                    if fields is not None:
                        self._encode(fields, body, payload, output)
                    return
            raise WireError("malformed")
        elif "optional" in layout:
            output.append(value is not None)
            if value is not None:
                self._encode(layout["optional"], body, value, output)
        else:
            if "sequence" in layout:
                item = layout["sequence"]
                write_uint(output, len(value), 32)
            else:
                item, length = layout["array"]
                if len(value) != length:
                    raise WireError("malformed")
            for element in value:
                self._encode(item, body, element, output)

    def _decode(self, layout, body, reader):
        layout = self._resolve(layout, body)
        if isinstance(layout, str):
            if layout in WIDTHS:
                number = reader.uint(WIDTHS[layout])
                return str(number) if number > MAX_SAFE_JSON_INTEGER else number
            if layout == "bool":
                return reader.flag()
            if layout == "string":
                data = reader.take(reader.uint(32))
                try:
                    return data.decode("utf-8")
                except UnicodeDecodeError as error:
                    raise WireError("malformed") from error
            return self._decode(self.schema["types"][layout], body, reader)
        if "fields" in layout:
            return {name: self._decode(field, body, reader) for name, field in layout["fields"]}
        if "variants" in layout:
            tag = reader.uint(32)
            if tag >= len(layout["variants"]):
                raise WireError("malformed")
            name, fields = layout["variants"][tag]
            return name if fields is None else {name: self._decode(fields, body, reader)}
        if "optional" in layout:
            return self._decode(layout["optional"], body, reader) if reader.flag() else None
        if "sequence" in layout:
            item, length = layout["sequence"], reader.uint(32)
            # Each LMP vector element consumes at least one byte.
            if length > len(reader.data) - reader.offset:
                raise WireError("malformed")
        else:
            item, length = layout["array"]
        return [self._decode(item, body, reader) for _ in range(length)]
