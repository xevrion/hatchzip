"""Independent Zstandard decoder selection for the experiments."""
from contextlib import contextmanager
from io import BytesIO
import subprocess


def decoder_version(binary):
    if binary:
        return subprocess.run([str(binary), "--version"], check=True, capture_output=True, text=True).stdout.strip()
    from compression import zstd
    return f"Python compression.zstd, libzstd {'.'.join(map(str, zstd.zstd_version_info))}"


@contextmanager
def open_decoder(path, binary):
    if binary:
        with subprocess.Popen([str(binary), "-dc", str(path)], stdout=subprocess.PIPE) as child:
            try:
                yield child.stdout
            finally:
                child.stdout.close()
                if child.wait():
                    raise RuntimeError("zstd decoder failed")
    else:
        from compression import zstd
        with zstd.open(path, "rb") as stream:
            yield stream


def decode_bytes(data, binary):
    if binary:
        return subprocess.run([str(binary), "-dc"], input=data, capture_output=True, check=True).stdout
    from compression import zstd
    with zstd.open(BytesIO(data), "rb") as stream:
        return stream.read()


def count_frames(path):
    """Count frames by walking Zstandard block headers without decoding data."""
    def read_exact(stream, length):
        data = stream.read(length)
        if len(data) != length:
            raise RuntimeError("truncated Zstandard frame")
        return data

    count = 0
    with path.open("rb") as stream:
        while magic := stream.read(4):
            if len(magic) != 4:
                raise RuntimeError("truncated frame magic")
            number = int.from_bytes(magic, "little")
            if 0x184D2A50 <= number <= 0x184D2A5F:
                size = int.from_bytes(read_exact(stream, 4), "little")
                if size > 4095:
                    raise RuntimeError("unexpected skippable frame size")
                read_exact(stream, size)
                continue
            if number != 0xFD2FB528:
                raise RuntimeError("invalid Zstandard frame magic")
            descriptor = read_exact(stream, 1)[0]
            if descriptor & 0x18:
                raise RuntimeError("reserved frame header bits")
            single = bool(descriptor & 0x20)
            fcs = (descriptor >> 6) & 3
            header = (0 if single else 1) + (0, 1, 2, 4)[descriptor & 3] + ((1 if single else 0), 2, 4, 8)[fcs]
            read_exact(stream, header)
            while True:
                block = int.from_bytes(read_exact(stream, 3), "little")
                kind, size = (block >> 1) & 3, block >> 3
                if kind == 3 or size > 131072:
                    raise RuntimeError("invalid Zstandard block")
                read_exact(stream, 1 if kind == 1 else size)
                if block & 1:
                    break
            if descriptor & 4:
                read_exact(stream, 4)
            count += 1
    return count
