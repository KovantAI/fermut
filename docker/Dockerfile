# fermut CI image: fermut + uv + git on Python 3.12.
#
# Build context = a directory holding the release's Linux wheels (the
# release workflow passes its `dist/`); pip picks the wheel matching the
# target arch. No PyPI fetch, so the image ships exactly the attested wheel.
#
#   docker build -f docker/Dockerfile dist/
#
# Your project's deps (pytest, coverage, pytest-cov) go in the project venv
# at job time (`uv sync`); fermut finds `.venv` on its own. uv downloads
# another Python if the project asks for one. ty runs embedded in fermut.

FROM ghcr.io/astral-sh/uv:0.14.0@sha256:63f073253f2826c7776cfd6072c08003422c4ada0ed87c7edc734ad2358f2c7f AS uv

FROM python:3.12-slim@sha256:d348349087e79cfc52b4a3eda389c62ff9cee8f71f01cafb9e0f4e3e7eb70c14

COPY --from=uv /uv /uvx /usr/local/bin/

# git: --diff-only/--since and history. CI checkouts are often owned by
# another uid than the container user; without safe.directory git refuses
# them ("dubious ownership") and diff-scoped runs see no changes.
RUN apt-get update \
    && apt-get install -y --no-install-recommends git \
    && rm -rf /var/lib/apt/lists/* \
    && git config --system --add safe.directory '*'

RUN --mount=type=bind,target=/dist \
    pip install --no-cache-dir --no-index --find-links /dist fermut \
    && fermut --version

# Jobs commonly run under an arbitrary uid with no writable HOME.
ENV UV_CACHE_DIR=/tmp/uv-cache \
    UV_LINK_MODE=copy

CMD ["fermut", "--help"]
