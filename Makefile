SHELL := bash

# Runs the app locally on http://localhost:3000, with the keys from .env.
# Starts the Kokoro container first if it exists but is stopped (see the README to create it).
.PHONY: start
start:
	@docker start kokoro >/dev/null 2>&1 || echo "Kokoro container not started; speech will fail until it runs"
	set -a; source <(grep '^B2_' .env | tr -d '"'); set +a; \
	CLERK_PUBLISHABLE_KEY=$$(grep '^NEXT_PUBLIC_CLERK_PUBLISHABLE_KEY=' .env | cut -d= -f2- | tr -d '"') cargo run
