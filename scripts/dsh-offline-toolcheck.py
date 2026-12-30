"""Inspect toolchain artifact shapes without executing or extracting them."""

import io
import os
import re
import stat
import struct
import sys
import zipfile
import zlib
from email.parser import HeaderParser

TARGET = "x86_64-unknown-linux-gnu"
TOOLS = frozenset(
    [
        "git",
        "cc",
        "rustc",
        "cargo",
        "rustfmt",
        "clippy",
        "node",
        "uv",
        "python",
        "zstandard",
    ]
)
ELF_MAGIC = b"\x7fELF"
ELF_HEADER = struct.Struct("<16sHHIQQQIHHHHHH")
PROGRAM_HEADER = struct.Struct("<IIQQQQQQ")
GLIBC_INTERPRETER = b"/lib64/ld-linux-x86-64.so.2\0"
ET_EXEC, ET_DYN = 2, 3
PT_LOAD, PT_INTERP = 1, 3
PF_X = 1

ZIP_END = struct.Struct("<4s4H2IH")
MAX_WHEEL_BYTES = 32 * 1024 * 1024
MAX_WHEEL_EXPANDED_BYTES = 64 * 1024 * 1024
MAX_WHEEL_ENTRIES = 1024
MAX_ZIP_DIRECTORY_BYTES = 256 * 1024
MAX_METADATA_BYTES = 16 * 1024
DIST_INFO = re.compile(r"zstandard-[A-Za-z0-9_.!+]+\.dist-info")
WHEEL_TAG = re.compile(
    r"[A-Za-z0-9_]+-[A-Za-z0-9_]+-"
    r"manylinux(?:1|2010|2014|_[0-9]+_[0-9]+)_x86_64"
)
SHARED_LIBRARY = re.compile(r"\.so(?:\.[^/]+)*$", re.IGNORECASE)
OTHER_NATIVE = (".pyd", ".dll", ".dylib", ".exe", ".a", ".o")


def require(condition):
    if not condition:
        raise ValueError


def check_elf(stream, size, *, shared):
    ident, kind, machine, version, entry, phoff, _, _, ehsize, phsize, phnum, *_ = (
        ELF_HEADER.unpack(stream.read(ELF_HEADER.size))
    )
    require(ident[:7] == ELF_MAGIC + b"\x02\x01\x01" and ident[7] in (0, 3))
    require(machine == 62 and version == 1)
    require(kind == ET_DYN if shared else kind in (ET_EXEC, ET_DYN))
    require((entry == 0) == shared)
    require(ehsize == ELF_HEADER.size and phsize == PROGRAM_HEADER.size)
    require(0 < phnum < 0xFFFF and ehsize <= phoff <= size - phsize * phnum)

    stream.seek(phoff)
    table = stream.read(phsize * phnum)
    require(len(table) == phsize * phnum)
    executable = False
    interpreter = None
    for (
        kind,
        flags,
        offset,
        address,
        _,
        filesz,
        memsz,
        align,
    ) in PROGRAM_HEADER.iter_unpack(table):
        if not kind:  # PT_NULL has no defined fields.
            continue
        require(not filesz or offset <= size - filesz)
        if kind == PT_LOAD:
            require(filesz <= memsz)
            if align > 1:
                require(align & (align - 1) == 0 and offset % align == address % align)
            if (
                flags & PF_X
                and filesz
                and (shared or address <= entry < address + filesz)
            ):
                executable = True
        elif kind == PT_INTERP:
            require(
                not shared and interpreter is None and filesz == len(GLIBC_INTERPRETER)
            )
            interpreter = offset

    require(executable)
    if interpreter is not None:
        stream.seek(interpreter)
        require(stream.read(len(GLIBC_INTERPRETER)) == GLIBC_INTERPRETER)


def check_zip_envelope(stream, size):
    # Bound the central directory before ZipFile reads it into memory.
    require(ZIP_END.size <= size <= MAX_WHEEL_BYTES)
    suffix_offset = max(0, size - ZIP_END.size - 0xFFFF)
    stream.seek(suffix_offset)
    suffix = stream.read(size - suffix_offset)
    require(len(suffix) == size - suffix_offset)
    end = suffix.rfind(b"PK\x05\x06")
    require(0 <= end <= len(suffix) - ZIP_END.size)
    _, disk, start_disk, on_disk, count, length, offset, comment = ZIP_END.unpack_from(
        suffix, end
    )
    require(end + ZIP_END.size + comment == len(suffix))
    require(
        disk == start_disk == 0 and on_disk == count and 0 < count <= MAX_WHEEL_ENTRIES
    )
    end_offset = suffix_offset + end
    require(length <= MAX_ZIP_DIRECTORY_BYTES and offset + length == end_offset)
    # The standard library also consults a ZIP64 locator directly before EOCD.
    if end_offset >= 20:
        stream.seek(end_offset - 20)
        require(stream.read(4) != b"PK\x06\x07")
    return count


def wheel_headers(archive, member):
    require(0 < member.file_size <= MAX_METADATA_BYTES)
    headers = HeaderParser().parsestr(archive.read(member).decode("utf-8"))
    require(not headers.defects)
    return headers


def check_wheel(stream, size):
    count = check_zip_envelope(stream, size)
    with zipfile.ZipFile(stream) as archive:
        members = archive.infolist()
        require(len(members) == count)
        require(sum(member.file_size for member in members) <= MAX_WHEEL_EXPANDED_BYTES)
        paths = set()
        roots = set()
        files = {}
        for member in members:
            name = member.orig_filename
            path = name.removesuffix("/")
            parts = path.split("/")
            require(name == member.filename and not any(c in name for c in "\\:\0"))
            require(all(part not in ("", ".", "..") for part in parts))
            key = path.casefold()
            require(key not in paths)
            paths.add(key)
            roots.add(parts[0])
            directory = member.is_dir()
            mode = stat.S_IFMT(member.external_attr >> 16)
            require(mode in (0, stat.S_IFDIR if directory else stat.S_IFREG))
            require(not member.flag_bits & 1)
            require(member.compress_type in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED))
            if not directory:
                require(len(parts) > 1)
                files[name] = member

        metadata_dirs = {root for root in roots if DIST_INFO.fullmatch(root)}
        require(len(metadata_dirs) == 1)
        dist_info = metadata_dirs.pop()
        require(roots <= {"zstandard", "zstandard.libs", dist_info})
        wheel = wheel_headers(archive, files[f"{dist_info}/WHEEL"])
        require(wheel.get_all("Wheel-Version") == ["1.0"])
        require(wheel.get_all("Root-Is-Purelib") == ["false"])
        tags = wheel.get_all("Tag", [])
        require(tags and all(WHEEL_TAG.fullmatch(tag) for tag in tags))
        metadata = wheel_headers(archive, files[f"{dist_info}/METADATA"])
        require(metadata.get_all("Name") == ["zstandard"])
        record = files[f"{dist_info}/RECORD"]
        require(record.file_size > 0)

        has_package_library = False
        for name, member in files.items():
            package = name.split("/", 1)[0]
            basename = name.rsplit("/", 1)[1]
            require(not basename.lower().endswith(OTHER_NATIVE))
            if SHARED_LIBRARY.search(basename):
                require(package in ("zstandard", "zstandard.libs"))
                library = archive.read(member)
                check_elf(io.BytesIO(library), len(library), shared=True)
                has_package_library |= package == "zstandard" and basename.endswith(
                    ".so"
                )
            else:
                with archive.open(member) as data:
                    prefix = data.read(len(ELF_MAGIC))
                    require(prefix != ELF_MAGIC)
                    if member is record:
                        # ZipFile checks the CRC at EOF, which a prefix read may never reach.
                        size_read = len(prefix)
                        for chunk in iter(lambda: data.read(64 * 1024), b""):
                            size_read += len(chunk)
                        require(size_read == record.file_size)
        require(has_package_library)


def main(args):
    if not (
        3 <= len(args) <= 1 + 2 * len(TOOLS) and len(args) % 2 and args[0] == TARGET
    ):
        print("invalid-input")
        return 1
    for tool, path in zip(args[1::2], args[2::2]):
        if tool not in TOOLS:
            print("invalid-input")
            return 1
        try:
            require(os.path.isabs(path))
            with open(path, "rb") as stream:
                info = os.fstat(stream.fileno())
                require(stat.S_ISREG(info.st_mode))
                if tool == "zstandard":
                    check_wheel(stream, info.st_size)
                else:
                    check_elf(stream, info.st_size, shared=False)
        except (
            OSError,
            ValueError,
            KeyError,
            EOFError,
            RuntimeError,
            struct.error,
            zipfile.BadZipFile,
            zipfile.LargeZipFile,
            zlib.error,
        ):
            print(tool)
            return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
