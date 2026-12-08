FROM ghcr.io/vectorize-io/hindsight:1.3.1
RUN uv pip install --python /app/api/.venv/bin/python "google-cloud-aiplatform>=1.38"
