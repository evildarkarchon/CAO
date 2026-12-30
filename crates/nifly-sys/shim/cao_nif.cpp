// CAO's plain C ABI over nifly (#460, #487). This Source Code Form is subject to
// the terms of the Mozilla Public License, v. 2.0; nifly itself is GPL-3.0.
//
// Contract, mirrored by `src/ffi.rs`:
// - A `CaoNif*` is an opaque handle owning one `nifly::NifFile`, the last
//   `OptResult` and a texture-reference snapshot. It has no internal locking.
// - Every entry point is `noexcept` and catches every C++ exception: unwinding
//   into Rust through `extern "C"` is undefined behaviour. A caught exception
//   returns -1, leaves its message for `cao_nif_last_error` and empties the
//   handle, as `cao_nif_clear` does.
// - Status returns: 0 ok; >0 nifly's own code, or a code the entry point
//   documents where nifly reports failure by null; -1 C++ exception; -2 bad
//   argument; -3 no Mesh is loaded.
// - An empty handle (new, cleared, or after a failed load or an exception) has
//   a null header block pointer, which nifly's readers and Save dereference.
//   Every entry point that reads or changes the Mesh refuses it with -3.
// - Meshes are loaded from bytes the caller read and serialized into an
//   in-memory buffer owned by the handle until the caller copies and releases
//   it. Texture paths are raw bytes in nifly's unspecified code page.
// - Nothing is null-checked: `handle` must be a live pointer from
//   `cao_nif_new`, every out-pointer must be writable, and every buffer must
//   hold `length` elements. Only an index or a stale snapshot is validated (-2).

#include "NifFile.hpp"

#include <cstddef>
#include <cstdint>
#include <cstring>
#include <exception>
#include <functional>
#include <istream>
#include <limits>
#include <new>
#include <ostream>
#include <stdexcept>
#include <streambuf>
#include <string>
#include <utility>
#include <vector>

using namespace nifly;

struct CaoNif {
    NifFile nif;
    OptResult lastOptimization;
    // The references `GetShapes()` x `GetTexturePathRefs()` yields, in nifly's
    // order, so a shared texture set appears once per shape.
    std::vector<std::reference_wrapper<std::string>> textures;
    bool texturesValid = false;
    std::vector<uint8_t> savedBytes;
    std::string lastError;
};

namespace {
constexpr int32_t kException = -1;
constexpr int32_t kBadArgument = -2;
constexpr int32_t kNotLoaded = -3;

void rememberError(CaoNif& handle, const char* message) noexcept {
    try {
        handle.lastError = message;
    } catch (...) {
        // Copying the message can itself fail to allocate; an empty message is
        // better than letting a second exception reach `noexcept` and terminate.
        handle.lastError.clear();
    }
}

// Load, Save and OptimizeFor replace or delete blocks, so any of them leaves
// the snapshot's references dangling.
void invalidateTextures(CaoNif& handle) noexcept {
    handle.textures.clear();
    handle.texturesValid = false;
}

// Releases the temporary serialization buffer and its heap capacity.
void releaseSavedBytes(CaoNif& handle) noexcept {
    std::vector<uint8_t>().swap(handle.savedBytes);
}

// Empties the handle: no Mesh, no snapshot, no optimization result, no saved
// bytes.
//
// After an exception this is what makes the handle safe again. NifFile::Load
// calls Clear(), reads the header (setting the block count), then fills the
// blocks, and only afterwards points the header back at them; an exception in
// between leaves a non-zero count over a null block pointer, which any later
// reader would index through. Clear() resets both.
void clearHandle(CaoNif& handle) noexcept {
    invalidateTextures(handle);
    releaseSavedBytes(handle);
    try {
        handle.nif.Clear();
        handle.lastOptimization = OptResult();
    } catch (...) {
        // Clear() only destroys blocks and empties containers, which does not
        // throw. Were it to, IsValid() is already false (Clear() resets that
        // flag first), so the kNotLoaded checks still keep every reader away.
    }
}

// Runs `body`, turning any C++ exception into kException and an empty handle,
// since the exception may have left the Mesh half-built or half-changed.
template <typename Body>
int32_t guard(CaoNif& handle, Body&& body) noexcept {
    try {
        handle.lastError.clear();
        return body();
    } catch (const std::exception& error) {
        rememberError(handle, error.what());
    } catch (...) {
        rememberError(handle, "an exception not derived from std::exception");
    }
    clearHandle(handle);
    return kException;
}

// A read-only, seekable stream buffer over bytes the caller owns, so a Mesh
// read into memory reaches nifly without a second copy. nifly's block readers
// only read forward, but answering seeks keeps the stream honest should one
// of them ask for its position.
class MemorySource final : public std::streambuf {
public:
    MemorySource(const uint8_t* bytes, std::size_t length) {
        // An empty buffer may come with a dangling pointer from Rust; a zero
        // length range never reads through it.
        char* begin = length == 0 ? nullptr : const_cast<char*>(reinterpret_cast<const char*>(bytes));
        setg(begin, begin, begin + length);
    }

protected:
    pos_type seekoff(off_type offset, std::ios_base::seekdir direction, std::ios_base::openmode which) override {
        if (!(which & std::ios_base::in)) return pos_type(off_type(-1));
        const off_type base =
            direction == std::ios_base::beg ? 0 : direction == std::ios_base::cur ? gptr() - eback() : egptr() - eback();
        return seekpos(pos_type(base + offset), which);
    }

    pos_type seekpos(pos_type position, std::ios_base::openmode which) override {
        const off_type target = off_type(position);
        if (!(which & std::ios_base::in) || target < 0 || target > egptr() - eback()) return pos_type(off_type(-1));
        setg(eback(), eback() + target, egptr());
        return position;
    }
};

// NifFile::Load from `stream`: 0, or nifly's 1 (bad header), 2 (unsupported
// version) or 3 (unknown block without block sizes). Failure leaves it empty.
int32_t loadFromStream(CaoNif& handle, std::istream& stream, bool isTerrain) {
    invalidateTextures(handle);
    NifLoadOptions options;
    options.isTerrain = isTerrain;
    return static_cast<int32_t>(handle.nif.Load(stream, options));
}

// A write-only, seekable stream buffer over a byte vector.
//
// `NifFile::Save` records `tellp()` before writing placeholder block sizes,
// writes every block and trailing padding, then calls `seekp(blockSizePos)` to
// overwrite the block sizes in place. Writes within the existing length
// overwrite in place without truncating the tail.
class MemorySink final : public std::streambuf {
public:
    explicit MemorySink(std::vector<uint8_t>& buffer) : buffer_(buffer) {}

protected:
    std::streamsize xsputn(const char* data, std::streamsize count) override {
        if (count <= 0) return 0;
        const std::size_t n = static_cast<std::size_t>(count);
        if (n > buffer_.max_size() - position_) {
            throw std::length_error("nifly serialized Mesh exceeds maximum buffer size");
        }
        const std::size_t end = position_ + n;
        if (end > buffer_.size()) {
            buffer_.resize(end);
        }
        std::memcpy(buffer_.data() + position_, data, n);
        position_ = end;
        return count;
    }

    int_type overflow(int_type character) override {
        if (traits_type::eq_int_type(character, traits_type::eof())) {
            return traits_type::not_eof(character);
        }
        const char byte = traits_type::to_char_type(character);
        return xsputn(&byte, 1) == 1 ? character : traits_type::eof();
    }

    pos_type seekoff(off_type offset, std::ios_base::seekdir direction, std::ios_base::openmode which) override {
        if (!(which & std::ios_base::out)) return pos_type(off_type(-1));
        off_type base = 0;
        switch (direction) {
            case std::ios_base::beg:
                base = 0;
                break;
            case std::ios_base::cur:
                base = static_cast<off_type>(position_);
                break;
            case std::ios_base::end:
                base = static_cast<off_type>(buffer_.size());
                break;
            default:
                return pos_type(off_type(-1));
        }
        if ((offset > 0 && base > std::numeric_limits<off_type>::max() - offset) ||
            (offset < 0 && base < std::numeric_limits<off_type>::min() - offset)) {
            return pos_type(off_type(-1));
        }
        return seekpos(pos_type(base + offset), which);
    }

    pos_type seekpos(pos_type position, std::ios_base::openmode which) override {
        if (!(which & std::ios_base::out)) return pos_type(off_type(-1));
        const off_type target = off_type(position);
        if (target < 0 || static_cast<std::size_t>(target) > buffer_.size()) {
            return pos_type(off_type(-1));
        }
        position_ = static_cast<std::size_t>(target);
        return pos_type(target);
    }

private:
    std::vector<uint8_t>& buffer_;
    std::size_t position_ = 0;
};

// NifFile::Save into `out`, checking stream state because nifly ignores write
// and seek failures once the stream starts out good.
int32_t saveToStream(CaoNif& handle, std::ostream& out) {
    const int32_t code = static_cast<int32_t>(handle.nif.Save(out));
    if (code != 0) return code;
    out.flush();
    return out.fail() ? int32_t{1} : int32_t{0};
}

const std::vector<std::string>* optimizationNames(const OptResult& result, int32_t field) noexcept {
    switch (field) {
        case 0: return &result.shapesVColorsRemoved;
        case 1: return &result.shapesNormalsRemoved;
        case 2: return &result.shapesPartTriangulated;
        case 3: return &result.shapesTangentsAdded;
        case 4: return &result.shapesParallaxRemoved;
        default: return nullptr;
    }
}

}  // namespace

extern "C" {

// An empty handle, or null if it cannot be allocated. Free it with cao_nif_free.
CaoNif* cao_nif_new() noexcept {
    try {
        return new CaoNif();
    } catch (...) {
        // Allocation or NifFile construction failed; the caller sees null.
        return nullptr;
    }
}

// Destroys a handle from cao_nif_new; null is a no-op.
void cao_nif_free(CaoNif* handle) noexcept { delete handle; }

// Empties the handle, as a failed load does; IsValid() is false afterwards.
void cao_nif_clear(CaoNif* handle) noexcept { clearHandle(*handle); }

// NifFile::Load from the `length` bytes at `bytes`, which the caller read from
// the file, so a file that cannot be opened is the caller's error and never
// nifly's code 1. Returns 0, or nifly's 1 (bad header), 2 (unsupported
// version) or 3 (unknown block without block sizes). Failure leaves it empty.
int32_t cao_nif_load_from_memory(CaoNif* handle, const uint8_t* bytes, std::size_t length, bool isTerrain) noexcept {
    return guard(*handle, [&] {
        MemorySource source(bytes, length);
        std::istream stream(&source);
        return loadFromStream(*handle, stream, isTerrain);
    });
}

// Serializes the loaded Mesh into `handle->savedBytes` and borrows the bytes
// via `*ptr` / `*length`. Call `cao_nif_release_saved_bytes` after copying the
// slice into Rust so reused handles do not retain duplicate Mesh buffers.
// Returns 0 on success, >0 if nifly or the output stream failed, -1 on C++
// exception, or -3 for an empty handle.
int32_t cao_nif_save_to_memory(CaoNif* handle, const uint8_t** ptr, std::size_t* length) noexcept {
    *ptr = nullptr;
    *length = 0;
    if (!handle->nif.IsValid()) return kNotLoaded;
    return guard(*handle, [&] {
        // Save's own Optimize() deletes unreferenced blocks.
        invalidateTextures(*handle);
        releaseSavedBytes(*handle);
        std::vector<uint8_t> bytes;
        MemorySink sink(bytes);
        std::ostream out(&sink);
        // Propagate MemorySink allocation/length exceptions into guard().
        out.exceptions(std::ios::badbit);
        const int32_t code = saveToStream(*handle, out);
        if (code != 0) return code;
        handle->savedBytes = std::move(bytes);
        *ptr = handle->savedBytes.data();
        *length = handle->savedBytes.size();
        return int32_t{0};
    });
}

// Frees the handle's temporary serialization buffer after the caller copies it.
void cao_nif_release_saved_bytes(CaoNif* handle) noexcept { releaseSavedBytes(*handle); }

// NifFile::IsValid: whether a load succeeded. An inline flag read; cannot throw.
bool cao_nif_is_valid(const CaoNif* handle) noexcept { return handle->nif.IsValid(); }

// NifFile::IsSSECompatible into *out. Guarded: GetShapes allocates. -3 for an
// empty handle.
int32_t cao_nif_is_sse_compatible(CaoNif* handle, bool* out) noexcept {
    if (!handle->nif.IsValid()) return kNotLoaded;
    return guard(*handle, [&] {
        *out = handle->nif.IsSSECompatible();
        return int32_t{0};
    });
}

// The loaded Mesh's header version into *file, *user and *stream: inline reads
// of the header, which cannot throw. -3 for an empty handle, whose header block
// pointer is null.
int32_t cao_nif_version(const CaoNif* handle, uint32_t* file, uint32_t* user, uint32_t* stream) noexcept {
    if (!handle->nif.IsValid()) return kNotLoaded;
    const NiVersion& version = handle->nif.GetHeader().GetVersion();
    *file = static_cast<uint32_t>(version.File());
    *user = version.User();
    *stream = version.Stream();
    return 0;
}

// NifFile::OptimizeFor towards the version (file, user, stream). The result is
// kept for cao_nif_opt_flags and cao_nif_opt_name*, replacing the last one.
// -3 for an empty handle.
int32_t cao_nif_optimize_for(CaoNif* handle, uint32_t file, uint32_t user, uint32_t stream,
                             bool headParts, bool removeParallax) noexcept {
    if (!handle->nif.IsValid()) return kNotLoaded;
    return guard(*handle, [&] {
        invalidateTextures(*handle);
        handle->lastOptimization = OptResult();
        OptOptions options;
        // SetFile also rebuilds the header version string that Save writes, so
        // set it before SetStream and SetUser.
        options.targetVersion.SetFile(static_cast<NiFileVersion>(file));
        options.targetVersion.SetStream(stream);
        options.targetVersion.SetUser(user);
        options.headParts = headParts;
        options.removeParallax = removeParallax;
        handle->lastOptimization = handle->nif.OptimizeFor(options);
        return int32_t{0};
    });
}

// Bit 0 versionMismatch, bit 1 dupesRenamed, from the last cao_nif_optimize_for.
uint32_t cao_nif_opt_flags(const CaoNif* handle) noexcept {
    const OptResult& result = handle->lastOptimization;
    return (result.versionMismatch ? 1u : 0u) | (result.dupesRenamed ? 2u : 0u);
}

// Field 0 vertex colours removed, 1 normals removed, 2 partitions triangulated,
// 3 tangents added, 4 parallax removed. An unknown field has no names.
std::size_t cao_nif_opt_name_count(const CaoNif* handle, int32_t field) noexcept {
    const auto* names = optimizationNames(handle->lastOptimization, field);
    return names ? names->size() : 0;
}

// Borrows one shape name; valid until the handle's next mutating call.
bool cao_nif_opt_name(const CaoNif* handle, int32_t field, std::size_t index, const char** ptr,
                      std::size_t* length) noexcept {
    const auto* names = optimizationNames(handle->lastOptimization, field);
    if (!names || index >= names->size()) return false;
    *ptr = (*names)[index].data();
    *length = (*names)[index].size();
    return true;
}

// (Re)builds the texture-reference snapshot and reports its length. -3 for an
// empty handle.
int32_t cao_nif_texture_count(CaoNif* handle, std::size_t* out) noexcept {
    if (!handle->nif.IsValid()) return kNotLoaded;
    return guard(*handle, [&] {
        invalidateTextures(*handle);
        for (auto* shape : handle->nif.GetShapes()) {
            const auto references = handle->nif.GetTexturePathRefs(shape);
            handle->textures.insert(handle->textures.end(), references.begin(), references.end());
        }
        handle->texturesValid = true;
        *out = handle->textures.size();
        return int32_t{0};
    });
}

// Borrows one texture path; valid until it is set or the snapshot is invalidated.
bool cao_nif_texture_get(const CaoNif* handle, std::size_t index, const char** ptr,
                         std::size_t* length) noexcept {
    if (!handle->texturesValid || index >= handle->textures.size()) return false;
    const std::string& path = handle->textures[index].get();
    *ptr = path.data();
    *length = path.size();
    return true;
}

// Assigns through the live reference, so a shared texture set sees the write
// at every index that refers to it. -3 when the handle was emptied since the
// snapshot, as an exception here empties it.
int32_t cao_nif_texture_set(CaoNif* handle, std::size_t index, const char* ptr, std::size_t length) noexcept {
    if (!handle->nif.IsValid()) return kNotLoaded;
    if (!handle->texturesValid || index >= handle->textures.size()) return kBadArgument;
    return guard(*handle, [&] {
        handle->textures[index].get().assign(ptr, length);
        return int32_t{0};
    });
}

// The message of the last caught exception; empty after a call that succeeded.
std::size_t cao_nif_last_error(const CaoNif* handle, const char** ptr) noexcept {
    *ptr = handle->lastError.data();
    return handle->lastError.size();
}

// Test support only; the mesh backend never calls it. Loads `length` bytes
// through a stream whose exception mask makes reading past their end throw
// std::ios_base::failure, so a test can drive a real C++ exception up through
// nifly's own frames into guard(). nifly never throws by itself, and the stream
// cao_nif_load_from_memory reads through has no exception mask, so no other
// input reaches this path on demand.
int32_t cao_nif_load_from_throwing_stream(CaoNif* handle, const uint8_t* bytes, std::size_t length) noexcept {
    return guard(*handle, [&] {
        MemorySource source(bytes, length);
        std::istream stream(&source);
        stream.exceptions(std::ios::eofbit | std::ios::failbit | std::ios::badbit);
        return loadFromStream(*handle, stream, false);
    });
}

// Test support only; the mesh backend never calls it. Writes to *out the length
// of the NIF header that starts the `length` bytes, so a test can cut a file
// inside its blocks, where NifFile::Load has already set the block count.
// Returns 0, 1 when no whole header parses, or -1 if parsing throws.
int32_t cao_nif_header_length(const uint8_t* bytes, std::size_t length, std::size_t* out) noexcept {
    try {
        MemorySource source(bytes, length);
        std::istream file(&source);
        NiHeader header;
        NiIStream stream(&file, &header);
        header.Get(stream);
        if (!header.IsValid() || !file) return 1;
        *out = static_cast<std::size_t>(file.tellg());
        return 0;
    } catch (...) {
        // Only a test reads this; it needs to know the header did not parse,
        // not why.
        return kException;
    }
}

}  // extern "C"
