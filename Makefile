# gecko-wasm build orchestration.
#
#   make firefox    shallow-clone (depth 1) the Gecko engine fork at the pinned commit
#   make vendor     vendor the Rust std deps for -Z build-std (vendor-std-deps.py)
#   make build      build the engine -> obj-full-emscripten/dist/bin/libxul.so (+ -r relink)
#   make configure  force a reconfigure (needed after changing configure inputs outside CONFIGURE_INPUTS, e.g. re-checked-out firefox/)
#   make libxul     build the gecko.js package: engine artifacts + the rspack ESM bundle (default)
#   make chrome-demo   build the library, then run the Firefox Vite demo
#   make chrome-assets   stage web/app's GRE asset archive from the objdir
#   make run        alias for chrome-demo
#   make web        alias for libxul (back-compat)
#   make clean      remove the gecko.js build outputs
#   make distclean  also remove the objdir and the firefox/ checkout
#
# The runnable build is the gecko.js package plus the Firefox-WASM application
# under web/app.
# Prereqs are not installed here (see README.md): emsdk (emscripten 6.0.1; bundles
# binaryen v130), rust 1.95 + rust-src + the wasm32-unknown-emscripten target,
# python3, and node + pnpm (for the gecko.js bundle). The build env vars below
# default sensibly but honor the environment (?=), so CI can override e.g.
# MOZBUILD_STATE_PATH / EM_BINARYEN_ROOT / EMSDK.

ROOT        := $(CURDIR)
FIREFOX_URL := https://github.com/HeyPuter/firefox.git
FIREFOX_REF := 2e1e835a5da5907e5ceef19aade58a7493f1e34d

# Pinned, repo-local emscripten. `make emsdk` clones the emsdk meta-repo here,
# installs + activates this version, and applies the WasmFS WISP-socket patches
# so WASMFS=1 builds keep working TCP sockets (patch-emsdk-wasmfs.mjs +
# emsdk-patches/wisp_socket.h). The whole build (engine + gecko.js relink) runs
# against $(EMSDK), exported below. Override EMSDK to reuse an existing install
# (then run `make emsdk` once to patch it -- the patch is idempotent).
EMSDK          ?= $(ROOT)/emsdk
EMSDK_VERSION  ?= 6.0.1
EMSDK_STAMP    := $(EMSDK)/.wisp-patched
WISP_PATCH_SRC := web/gecko.js/patch-emsdk-wasmfs.mjs web/gecko.js/emsdk-patches/wisp_socket.h

EM_CONFIG           ?= $(ROOT)/em_config
MOZCONFIG           ?= $(ROOT)/mozconfig.full.emscripten
MOZBUILD_STATE_PATH ?= $(HOME)/.mozbuild
# RELEASE=1 turns on optimizations: -O3 at the emcc relink so wasm-opt's passes run
# over the final module (and -O3 engine codegen). NOTE: RELEASE does NOT enable engine
# LTO -- that's the separate LTO knob below.
RELEASE             ?=
# LTO=1 enables cross-module ThinLTO for the engine (mozconfig reads GECKO_LTO). It is
# independent of RELEASE because the libxul LTO link needs a big-RAM host (>54 GiB) --
# the standard CI runner OOM-kills it. Only set LTO=1 on a ~64 GiB+ machine. Off by
# default so RELEASE builds are reliable (optimized + wasm-opt, just no engine LTO).
LTO                 ?=
export EM_CONFIG MOZCONFIG MOZBUILD_STATE_PATH EMSDK
export GECKO_RELEASE := $(RELEASE)
export GECKO_LTO := $(LTO)
# Pin the build timestamp for the whole build. The `build` target runs `mach build` TWICE
# with the libxul `-r` relink in between (see that recipe). mach regenerates buildid.cpp
# from the current time on each pass; a changed build id recompiles buildid.o (linked into
# libxul) and makes the relinked libxul.so look stale -- so the second pass re-links libxul
# as `-shared` and hits the wasm-ld SIGSEGV again, failing the build. A fixed MOZ_BUILD_DATE
# (14 digits, YYYYMMDDHHMMSS -- mach ignores any other length) keeps the build id identical
# across both passes, so pass 2 sees libxul.so up to date and skips the link. Evaluated
# once at make startup, so both passes inherit the same value.
export MOZ_BUILD_DATE := $(shell date +%Y%m%d%H%M%S)

# Engine build output (RELEASE uses its own objdir, matching the mozconfig + the
# gecko.js build script). `libxul` keys off this existing to decide whether a first
# engine build is needed.
OBJDIR := $(ROOT)/obj-full-emscripten$(if $(RELEASE),-release)
LIBXUL := $(OBJDIR)/dist/bin/libxul.so

# The files we treat as "configuration": editing one of these should force a
# reconfigure, anything else should not. `mach build` decides on its own whether
# to re-run configure by comparing config.status against EVERY entry in
# $(OBJDIR)/config_status_deps.in -- 100+ files, almost all of them Gecko's
# mach/mozbuild infra + version stamps, NOT our config. Re-checking out firefox/
# (or any op that bumps those mtimes) then forces a spurious reconfigure. The
# `build` recipe below bumps config.status past that broader list unless one of
# these real inputs actually changed, so only OUR config changes reconfigure.
CONFIGURE_INPUTS := $(MOZCONFIG) $(EM_CONFIG)

.PHONY: all release firefox vendor configure build web run clean distclean \
        libxul chrome-demo chrome-assets worker-assets emsdk

all: libxul

# Pull + install + activate the pinned emsdk locally, then apply the WasmFS
# socket patches. The stamp depends on our patch sources, so editing them
# re-patches (and invalidates the cached libwasmfs so it rebuilds). Installing
# the toolchain downloads ~2GB the first time.
emsdk: $(EMSDK_STAMP)
$(EMSDK_STAMP): $(WISP_PATCH_SRC)
	@if [ ! -x "$(EMSDK)/emsdk" ]; then \
	  echo ">> cloning emsdk -> $(EMSDK)"; \
	  git clone https://github.com/emscripten-core/emsdk.git "$(EMSDK)"; \
	fi
	cd "$(EMSDK)" && ./emsdk install $(EMSDK_VERSION) && ./emsdk activate $(EMSDK_VERSION)
	node web/gecko.js/patch-emsdk-wasmfs.mjs
	@touch "$@"

# Optimized build (engine LTO + wasm-opt). NOTE: toggling RELEASE changes the
# mozconfig (--enable-lto), which forces a full reconfigure + rebuild of libxul.
release:
	$(MAKE) all RELEASE=1

# Pinned shallow clone. GitHub serves arbitrary reachable SHAs, so we fetch the
# exact commit at depth 1 (no submodule, no full history). The firefox/.git guard
# makes this a no-op once the checkout exists; to move the pin, bump FIREFOX_REF
# and `rm -rf firefox` (or `make distclean`).
firefox: firefox/.git
firefox/.git:
	git init -q firefox
	git -C firefox remote add origin $(FIREFOX_URL) 2>/dev/null || true
	git -C firefox fetch --depth 1 origin $(FIREFOX_REF)
	git -C firefox checkout -q --detach FETCH_HEAD
	@echo ">> firefox at $$(git -C firefox rev-parse --short HEAD)"

vendor: firefox
	python3 vendor-std-deps.py

build: firefox vendor $(EMSDK_STAMP)
	@# Keep mach from reconfiguring on unrelated mtime changes: if none of our
	@# CONFIGURE_INPUTS are newer than config.status, touch it so it stays newer
	@# than everything in config_status_deps.in (mach then skips configure). If a
	@# real config input IS newer, leave config.status alone so mach reconfigures.
	@if [ -f "$(OBJDIR)/config.status" ]; then \
	  changed=$$(find $(CONFIGURE_INPUTS) -newer "$(OBJDIR)/config.status" 2>/dev/null); \
	  if [ -n "$$changed" ]; then \
	    echo ">> config input changed, mach will reconfigure:"; echo "$$changed"; \
	  else \
	    touch "$(OBJDIR)/config.status"; \
	  fi; \
	fi
	@# emscripten 6.0.x: the first `mach build` compiles everything but FAILS at the
	@# libxul.so `-shared` link (wasm-ld SIGSEGVs in the ElemSection writer on the huge
	@# module). relink-engine-r.sh relinks libxul/libnss3/libgkcodecs as `-r` relocatable
	@# objects (also required so the embedder static-links them instead of treating them
	@# as dynamic side modules); a second `mach build` then skips the up-to-date link and
	@# finishes the resource/chrome tiers. (|| true masks only the expected link failure;
	@# any real error resurfaces in the second build.)
	cd firefox && ./mach build || true
	bash web/gecko.js/relink-engine-r.sh
	cd firefox && ./mach build

# Force a reconfigure. Needed when you change something configure inspects that
# isn't in CONFIGURE_INPUTS (e.g. after re-checking out firefox/): `build` above
# only reconfigures when $(CONFIGURE_INPUTS) change, so use this otherwise.
configure: firefox vendor $(EMSDK_STAMP)
	cd firefox && ./mach configure

# Back-compat alias: the old embed-xul web build was removed; the web build IS the
# gecko.js package now.
web: libxul

# Build + serve the basic embed demo (Vite dev server with COOP/COEP + a WISP proxy).
run: chrome-demo

# --- gecko.js library + demos (pnpm monorepo) -----------------------------
# Build the gecko.js package (the default `all` target): the engine artifacts
# (build/build-lib.sh stages a MINIMAL gre-stage -> gecko.{js,wasm,data,worker.js})
# + the rspack ESM bundle. Builds the engine (libxul.so) first if there isn't one.
libxul: $(EMSDK_STAMP)
	@test -e "$(LIBXUL)" || $(MAKE) build
	corepack pnpm --dir web install
	corepack pnpm --dir web --filter gecko.js run build

# --- chrome-demo asset archive ---------------------------------------------
# gecko.data is intentionally stripped to stay minimal, so chrome-demo ships the
# non-binary GRE resource set from the engine objdir plus the Firefox browser/
# app dir as web/app/public/chrome-assets.tar.zst (+ chrome-assets.json
# carrying the uncompressed size, which the in-browser zstd decode needs up
# front). The runtime downloads it and serves it to the engine from memory
# (web/app/src/chrome-fs.ts). Skips when nothing under the sources is newer
# than the archive. Honors GECKO_OBJDIR (default: $(OBJDIR)) and CHROME_FULL=1.
CHROME_OBJDIR   := $(or $(GECKO_OBJDIR),$(OBJDIR))
CHROME_GRE_SRC  := $(CHROME_OBJDIR)/dist/bin
CHROME_FONT_SRC := $(ROOT)/firefox/toolkit/components/pdfjs/content/web/standard_fonts
CHROME_PUBLIC   := web/app/public
CHROME_ARCHIVE  := $(CHROME_PUBLIC)/chrome-assets.tar.zst
CHROME_MANIFEST := $(CHROME_PUBLIC)/chrome-assets.json
# Optional CJK font injected into both Gecko font directories. Example:
#   make chrome-assets CHROME_CJK_FONT=/path/NotoSansSC-VariableFont_wght.ttf
CHROME_CJK_FONT ?= $(ROOT)/third_party/fonts/NotoSansSC-VariableFont_wght.ttf
CHROME_LANGPACK ?= $(ROOT)/third_party/langpacks/firefox-153.0a1.zh-CN.langpack.xpi
CHROME_LANGPACK_OVERLAY := $(ROOT)/web/app/langpacks/zh-CN
CHROME_ASSET_INPUTS := "$(CHROME_GRE_SRC)" "$(CHROME_FONT_SRC)" \
  $(if $(CHROME_CJK_FONT),"$(CHROME_CJK_FONT)") \
  $(if $(CHROME_LANGPACK),"$(CHROME_LANGPACK)" "$(CHROME_LANGPACK_OVERLAY)")

CHROME_EXCLUDES := \
  '*.so' \
  '*.wasm' \
  '*.a' \
  '*.data' \
  '*.dbg' \
  '*.symbols' \
  '/firefox' \
  '/firefox-bin' \
  '/pingsender' \
  '/nsinstall' \
  '/nsinstall_real'
# The executable names are anchored to the rsync transfer ROOT (leading slash) so
# they drop only dist/bin/<exe>, NOT nested directories that share the name. A bare
# `firefox` matched any path component and wrongly excluded the devtools debugger's
# client/firefox/ (commands.js, create.js) and netmonitor's src/utils/firefox/ ->
# the debugger devtools panel was blank with "Missing chrome or resource URL:
# resource://devtools/client/debugger/src/client/firefox/commands.js".

# Trim heavy, optional feature trees from the chrome bundle unless CHROME_FULL=1
# (which ships the complete Firefox asset set). None are needed to boot or render
# pages: hyphenation dicts (cosmetic line breaks) and spellcheck dicts.
# chrome/remote (Remote Agent / CDP+WebDriver, ~720K) must ship: this build has
# ENABLE_WEBDRIVER, so browser.js's gRemoteControl dereferences the Marionette
# service on EVERY chrome-window load (gBrowserInit.onLoad -> updateVisualCue).
# Excluding it left remote.manifest pointing at missing files -> the lazy service
# getter failed -> `Marionette` undefined -> onLoad threw before registering
# _delayedStartup, so PanelUI/BookmarkingUI/FullZoom etc. never initialized
# (first symptom: hamburger menu "PanelUI.panel is undefined").
# For pdf.js, keep the small integration modules in chrome/pdfjs/content/*.sys.mjs
# (PdfjsContextMenu/PdfStreamConverter/PdfJs are eagerly imported -- e.g. by the
# context-menu actor; dropping all of pdfjs broke right-click) and only drop the
# heavy viewer UI + engine (content/web ~4.6 MB + content/build ~3 MB). PDF *viewing*
# is disabled; PDFs download instead. (Excluded chrome.manifest entries remain, so a
# feature only errors if actually invoked.) Together ~15 MB uncompressed off the tar.
ifeq ($(CHROME_FULL),)
CHROME_EXCLUDES += \
  '/chrome/pdfjs/content/web' \
  '/chrome/pdfjs/content/build' \
  '/hyphenation' \
  '/dictionaries'
endif

chrome-assets:
	@if [ ! -d "$(CHROME_GRE_SRC)" ]; then \
	  echo "chrome-assets: missing $(CHROME_GRE_SRC); build the engine first (make build)" >&2; exit 1; fi
	@if [ ! -d "$(CHROME_FONT_SRC)" ]; then \
	  echo "chrome-assets: missing $(CHROME_FONT_SRC); the firefox/ source checkout is required for bundled fonts" >&2; exit 1; fi
	@if [ -n "$(CHROME_CJK_FONT)" ] && [ ! -f "$(CHROME_CJK_FONT)" ]; then \
	  echo "chrome-assets: CJK font not found: $(CHROME_CJK_FONT)" >&2; exit 1; fi
	@if [ -n "$(CHROME_LANGPACK)" ] && [ ! -f "$(CHROME_LANGPACK)" ]; then \
	  echo "chrome-assets: language pack not found: $(CHROME_LANGPACK)" >&2; exit 1; fi
	@if [ -f "$(CHROME_ARCHIVE)" ] && [ -f "$(CHROME_MANIFEST)" ] && \
	  [ -z "$$(find $(CHROME_ASSET_INPUTS) -newer "$(CHROME_ARCHIVE)" -print -quit)" ] && \
	  [ -z "$$(find $(CHROME_ASSET_INPUTS) -newer "$(CHROME_MANIFEST)" -print -quit)" ]; then \
	  echo ">> $(CHROME_ARCHIVE) up to date"; exit 0; \
	fi; \
	set -e; \
	stage=$$(mktemp -d); tarfile=$$(mktemp); \
	trap 'rm -rf "$$stage" "$$tarfile" "$(CHROME_ARCHIVE).tmp"' EXIT; \
	rsync -aL $(patsubst %,--exclude=%,$(CHROME_EXCLUDES)) "$(CHROME_GRE_SRC)/" "$$stage/"; \
	if [ -n "$(CHROME_LANGPACK)" ]; then \
	  printf '%s  %s\n' \
	    '344416b06f68c5b0a1bc1bb8ea70c373b4f77c47ad6b22c6986146bad31839a0' \
	    '$(CHROME_LANGPACK)' | sha256sum -c -; \
	  unzip -q -o '$(CHROME_LANGPACK)' -d "$$stage"; \
	  cp -a '$(CHROME_LANGPACK_OVERLAY)/.' "$$stage/"; \
	  printf '\nopen-tabs-sidebar-shortcut =\n    .key = L\n' \
	    >> "$$stage/browser/localization/zh-CN/browser/browserSets.ftl"; \
	  printf 'zh-CN\n' > "$$stage/default.locale"; \
	  if [ -f "$$stage/res/multilocale.txt" ]; then \
	    printf 'zh-CN\n' > "$$stage/res/multilocale.txt"; \
	  fi; \
	  printf 'manifest chrome/zh-CN.manifest\n' >> "$$stage/browser/chrome.manifest"; \
	fi; \
	for dest in fonts browser/fonts; do \
	  mkdir -p "$$stage/$$dest"; \
	  cp "$(CHROME_FONT_SRC)"/*.ttf "$$stage/$$dest/"; \
	  if [ -n "$(CHROME_CJK_FONT)" ]; then \
	    cp "$(CHROME_CJK_FONT)" "$$stage/$$dest/"; \
	  fi; \
	done; \
	tar -cf "$$tarfile" -C "$$stage" .; \
	size=$$(stat -c%s "$$tarfile"); \
	mkdir -p "$(CHROME_PUBLIC)"; \
	zstd -q -f -19 "$$tarfile" -o "$(CHROME_ARCHIVE).tmp"; \
	chmod 644 "$(CHROME_ARCHIVE).tmp"; \
	printf '{"uncompressedSize":%s}\n' "$$size" > "$(CHROME_MANIFEST)"; \
	mv "$(CHROME_ARCHIVE).tmp" "$(CHROME_ARCHIVE)"; \
	echo ">> wrote $(CHROME_ARCHIVE) ($$size bytes uncompressed)"

# Run the Vite demo (build the library first). `chrome-demo` supplies the
# complete Firefox front-end files.
chrome-demo: libxul chrome-assets
	corepack pnpm --dir web --filter chrome-demo dev

# Build the static Worker app and split oversized files under Cloudflare's
# per-asset limit.
worker-assets: chrome-assets
	corepack pnpm --dir web --filter chrome-demo build
	node scripts/package-firefox-web.mjs web/app/dist public

clean:
	rm -f  web/gecko.js/wasm/gecko.js web/gecko.js/wasm/gecko.wasm web/gecko.js/wasm/gecko.data \
	       web/gecko.js/wasm/gecko.worker.js web/gecko.js/wasm/gecko.debug.wasm \
	       web/gecko.js/wasm/gecko.wasm.zst web/gecko.js/wasm/gecko.data.zst \
	       web/gecko.js/wasm/gecko-assets.json \
	       web/gecko.js/build/*.stripped.so web/gecko.js/build/*.o web/gecko.js/build/link.err
	rm -rf web/gecko.js/build/gre-stage web/gecko.js/dist

distclean: clean
	rm -rf obj-full-emscripten obj-full-emscripten-release firefox
