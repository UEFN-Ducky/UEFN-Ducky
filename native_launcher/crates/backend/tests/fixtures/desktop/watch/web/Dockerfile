FROM ${PYTHON_IMAGE:?}
WORKDIR /app
COPY package.json /app/package.json
COPY src /app/src
CMD ["python3", "-m", "http.server", "8080", "--directory", "/app"]
