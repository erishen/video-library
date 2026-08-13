SHELL := /bin/bash

BIN := video-library
FE_DIR := frontend

.PHONY: help build run dev start scan test fmt check clean \
        down \
        fe-install fe-dev fe-build fe-clean \
        smoke

help: ## 显示可用命令
	@grep -E '^[a-zA-Z_-]+:.*?## ' $(MAKEFILE_LIST) | awk 'BEGIN {FS = ":.*?## "}; {printf "  \033[36m%-14s\033[0m %s\n", $$1, $$2}'

## ---------- 后端 ----------

build: ## 编译 release 版后端 + 前端生产产物
	cargo build --release
	cd $(FE_DIR) && npm run build

run: ## 以 debug 模式运行后端（需先 cp .env.example .env；托管 frontend/dist）
	cargo run

start: ## 生产式后台启动（release 后端 + 前端构建，日志落 data/app.log）
	@mkdir -p data
	cargo build --release
	cd $(FE_DIR) && npm run build
	@nohup ./target/release/$(BIN) > data/app.log 2>&1 &
	@echo "started, pid $$!; log -> data/app.log"

dev: ## 同时启动前后端（release 后端 + vite，Ctrl+C 一起退出）
	@bash scripts/dev-up.sh

test: ## 运行后端单元测试
	cargo test

fmt: ## 格式化 Rust 代码
	cargo fmt --all

check: ## 编译检查（快速，验证代码可编译）
	cargo check

## ---------- 前端 ----------

fe-install: ## 安装前端依赖
	cd $(FE_DIR) && npm install

fe-dev: ## 启动前端开发服务器（代理 /api 到后端）
	cd $(FE_DIR) && npm run dev

fe-build: ## 构建前端生产产物（frontend/dist）
	cd $(FE_DIR) && npm run build

fe-clean: ## 清理前端产物与依赖
	rm -rf $(FE_DIR)/dist $(FE_DIR)/node_modules

## ---------- 其他 ----------

down: ## 释放前后端占用的 3200/5173 端口
	@lsof -ti tcp:3200 2>/dev/null | xargs kill 2>/dev/null || true
	@lsof -ti tcp:5173 2>/dev/null | xargs kill 2>/dev/null || true
	@echo "端口 3200/5173 已释放"

smoke: ## 端到端冒烟测试（需后端已启动）
	@echo "健康检查:"
	@curl -s http://127.0.0.1:3200/health && echo
	@echo "统计:"
	@curl -s http://127.0.0.1:3200/api/stats && echo

clean: ## 清理构建产物与本地数据
	cargo clean
	rm -rf data