.PHONY: help dev dev-stop web build build-voice build-agent build-docker push-docker test test-rust test-web test-voice docker-up docker-down clean

help:
	@echo "xa-companion common commands (delegates to ./scripts/xa.sh):"
	@echo "  make dev          - Rebuild (web + workspace + xa-agent) & restart local dev server"
	@echo "  make dev-stop     - Stop local dev server"
	@echo "  make web          - Type-check and build frontend (packages/xa-web/dist)"
	@echo "  make build        - Build all (frontend + release Rust + xa-voice + xa-agent + Docker images)"
	@echo "  make build-voice  - Set up xa-voice Python venv, deps, compile check, and models"
	@echo "  make build-agent  - Cross-compile static xa-agent binary for Xiaomi LX06"
	@echo "  make build-docker - Build local Docker images (xa-companion & xa-companion-voice)"
	@echo "  make push-docker  - Build & push multi-arch Docker images to GHCR (set GHCR_USER/GHCR_TOKEN)"
	@echo "  make test         - Run frontend build and Rust workspace tests"
	@echo "  make docker-up    - Build and start via docker compose"
	@echo "  make docker-down  - Stop docker compose stack"

dev:
	./scripts/xa.sh dev restart --build && ./scripts/xa.sh dev logs

dev-stop:
	./scripts/xa.sh dev stop

web:
	./scripts/xa.sh build web

build:
	./scripts/xa.sh build all --release

build-voice:
	./scripts/xa.sh build voice

build-agent:
	./scripts/xa.sh build agent

build-docker:
	./scripts/xa.sh build docker

push-docker:
	./scripts/xa.sh push-docker

test:
	./scripts/xa.sh test web
	./scripts/xa.sh test rust

test-web:
	./scripts/xa.sh test web

test-rust:
	./scripts/xa.sh test rust

test-voice:
	./scripts/xa.sh test voice

docker-up:
	docker compose up -d --build

docker-down:
	docker compose down

clean:
	./scripts/xa.sh clean
