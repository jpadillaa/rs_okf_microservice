#!/usr/bin/env bash
# Aceptación de la imagen del segmentador (plan 5, SEG7): arranca la imagen, envía por
# HTTP cada ZIP del corpus de tools/seg_corpus.sh y verifica cada entrega con
# tools/seg_acceptance.py, primero de una en una y después con cuatro clientes sobre dos
# cupos. Termina con SIGTERM y comprueba el apagado ordenado.
# Uso: tools/seg_smoke.sh IMAGEN [CORPUS]   (CORPUS por defecto: target/seg-corpus)
set -euo pipefail

image=${1:?uso: tools/seg_smoke.sh IMAGEN [CORPUS]}
corpus=${2:-target/seg-corpus}
port=18091
name=okf-seg-smoke-$RANDOM-$$
cleanup() { docker rm -f "$name" >/dev/null 2>&1 || true; }
trap cleanup EXIT

docker run -d --name "$name" -p "127.0.0.1:$port:8090" -e OKF_SEG_SLOTS=2 "$image" >/dev/null
for _ in $(seq 60); do
    curl -fsS "http://127.0.0.1:$port/health" >/dev/null 2>&1 && break
    sleep 0.5
done
curl -fsS "http://127.0.0.1:$port/health" >/dev/null
docker logs "$name" 2>&1 | grep -q "Landlock disponible" \
    || echo "aviso: Landlock no disponible en este anfitrión" >&2

uv run tools/seg_acceptance.py "http://127.0.0.1:$port" "$corpus" --container "$name"
uv run tools/seg_acceptance.py "http://127.0.0.1:$port" "$corpus" --container "$name" --concurrency 4

docker kill --signal TERM "$name" >/dev/null
status=$(docker wait "$name")
test "$status" = 0 || { echo "el segmentador terminó con $status" >&2; exit 1; }
docker logs "$name" 2>&1 | grep -q "apagado: se cierra la admisión"
echo "segmentador aceptado"
