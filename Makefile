.PHONY: help dev dev-all dev-voice dev-voice-runtime dev-web dev-agent log dev-shell dev-native dev-native-stop dev-runtime dev-stop web demo build build-voice build-agent build-docker push-docker test test-rust test-web test-voice clean

help:
	@echo "xa-buddy common commands (delegates to ./scripts/xa.py):"
	@echo "  make dev          - Incremental Linux build and start Docker on :37890"
	@echo "  make dev-all      - Start xa-server and xa-voice together"
	@echo "  make dev-voice    - Start or refresh xa-voice only"
	@echo "  make dev-stop     - Stop all development containers"
	@echo "  make dev-web      - Refresh the mounted Web UI"
	@echo "  make dev-agent    - Build and publish the speaker binary (default aarch64)"
	@echo "  make dev-runtime  - Rebuild the xa-server development image"
	@echo "  make dev-voice-runtime - Rebuild the xa-voice development image"
	@echo "  make dev-logs          - Follow logs for all development services"
	@echo "  make dev-shell    - Open a shell in the development container"
	@echo "  make dev-native   - Run on the host instead (stop with dev-native-stop)"
	@echo "  make web          - Type-check and build frontend (packages/xa-web/dist)"
	@echo "  make demo         - Build and preview static Demo locally (PORT=4173, output target/demo-web)"
	@echo "  make build        - Build all (frontend + release Rust + xa-voice + xa-agent + Docker images)"
	@echo "  make build-voice  - Set up xa-voice Python venv, deps, compile check, and models"
	@echo "  make build-agent  - Cross-compile static xa-agent binary for Xiaomi LX06"
	@echo "  make build-docker - Build local Docker images (xa-buddy, xa-buddy-python, xa-buddy-voice)"
	@echo "  make push-docker  - Build & push multi-arch Docker images to GHCR (set GHCR_USER/GHCR_TOKEN)"
	@echo "  make test         - Run frontend build and Rust workspace tests"

dev:
	./scripts/xa.py docker-dev start

dev-all dev-logs dev-voice dev-voice-runtime dev-stop dev-web dev-agent dev-shell dev-runtime:
	./scripts/xa.py docker-dev $(@:dev-%=%)

dev-native:
	./scripts/xa.py dev restart --build && ./scripts/xa.py dev logs

dev-native-stop:
	./scripts/xa.py dev stop

web:
	./scripts/xa.py build web

demo:
	./scripts/xa.py demo $(if $(PORT),--port $(PORT),)

build:
	./scripts/xa.py build all --release

build-voice:
	./scripts/xa.py build voice

build-agent:
	./scripts/xa.py build agent

build-docker:
	./scripts/xa.py build docker

push-docker:
	./scripts/xa.py push-docker

test:
	./scripts/xa.py test web
	./scripts/xa.py test rust

test-web:
	./scripts/xa.py test web

test-rust:
	./scripts/xa.py test rust

test-voice:
	./scripts/xa.py test voice

clean:
	./scripts/xa.py clean
release:
	./scripts/xa.py release $(ARGS)
