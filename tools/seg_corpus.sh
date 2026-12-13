#!/usr/bin/env bash
# Corpus de entrada del segmentador (plan 5, SEG1): convierte con la imagen del
# conversor cada original público de examples/ y descarga el ZIP completo que publica
# GET /jobs/{id}/bundle. Las carpetas esperado/ no sirven de entrada: normalizan campos
# y representan binarios por su huella.
#
# Registra en manifest.json la revisión y la configuración del productor de cada ZIP:
# imagen, versión y commit del conversor, perfil, conversion_id, configuración y su
# huella, estado y huellas del original y del ZIP. Los ZIP no se versionan.
#
# Uso: tools/seg_corpus.sh IMAGEN [SALIDA]   (SALIDA por defecto: target/seg-corpus)
# Variables del conversor, como OKF_OCR_ENABLED, se pasan al worker con -e si están
# definidas en el entorno.
set -euo pipefail

image=${1:?uso: tools/seg_corpus.sh IMAGEN [SALIDA]}
out=${2:-target/seg-corpus}
port=18090
volume=okf-corpus-$RANDOM-$$
api=okf-corpus-api-$RANDOM-$$
postgres=okf-corpus-postgres-$RANDOM-$$
network=okf-corpus-net-$RANDOM-$$
postgres_image=postgres:17-bookworm@sha256:839fbb5a4942a7758dd93e18b42ea5649807491a0545b5eeeb8f0b8bb11857a5
env_file=$(mktemp)
cleanup() {
    docker rm -fv "$api" >/dev/null 2>&1 || true
    docker rm -fv "$postgres" >/dev/null 2>&1 || true
    docker network rm "$network" >/dev/null 2>&1 || true
    docker volume rm "$volume" >/dev/null 2>&1 || true
    rm -f "$env_file"
}
trap cleanup EXIT

# Originales públicos, como los recorre golden.rs.
samples=()
while IFS= read -r sample; do
    samples+=("$sample")
done < <(find examples/pptx examples/docx examples/xlsx examples/pdf -type f \
    \( -name '*.pptx' -o -name '*.docx' -o -name '*.xlsx' -o -name '*.pdf' \) \
    -not -path '*/esperado/*' -not -path '*/cobertura/*' | LC_ALL=C sort)
[[ ${#samples[@]} -gt 0 ]] || { echo "no hay originales en examples/" >&2; exit 1; }

docker volume create "$volume" >/dev/null
docker network create "$network" >/dev/null
docker run -d --name "$postgres" --network "$network" --network-alias postgres \
    -e POSTGRES_USER=okf -e POSTGRES_PASSWORD=corpus_password -e POSTGRES_DB=okf "$postgres_image" >/dev/null
for _ in $(seq 60); do
    docker exec "$postgres" pg_isready -U okf -d okf >/dev/null 2>&1 && break
    sleep 0.5
done
printf '%s\n' 'OKF_DATABASE_URL=postgresql://okf:corpus_password@postgres:5432/okf?sslmode=disable' > "$env_file"
docker run -d --name "$api" --network "$network" --env-file "$env_file" -p "127.0.0.1:$port:8080" \
    -v "$volume:/data" "$image" api --bind 0.0.0.0:8080 >/dev/null
for _ in $(seq 60); do
    curl -s -o /dev/null "http://127.0.0.1:$port/jobs/ninguno" && break
    sleep 0.5
done

ids=()
for sample in "${samples[@]}"; do
    ids+=("$(curl -sf -F "file=@$sample" "http://127.0.0.1:$port/jobs" | jq -r .job_id)")
done
worker_env=()
while IFS= read -r name; do
    worker_env+=(-e "$name")
done < <(env | sed -n 's/^\(OKF_[A-Z_]*\)=.*/\1/p' | grep -v '^OKF_DATABASE_URL$' || true)
docker run --rm --network "$network" --env-file "$env_file" ${worker_env[@]+"${worker_env[@]}"} \
    -v "$volume:/data" "$image" worker --once

rm -rf "$out"
mkdir -p "$out"
entries=()
for i in "${!samples[@]}"; do
    sample=${samples[$i]}
    id=${ids[$i]}
    job=$(curl -sf "http://127.0.0.1:$port/jobs/$id")
    status=$(jq -r .status <<<"$job")
    case $status in
        complete | partial) ;;
        *) echo "$sample: $status" >&2; exit 1 ;;
    esac
    zip="$out/${sample#examples/}.zip"
    mkdir -p "$(dirname "$zip")"
    curl -sf -o "$zip" "http://127.0.0.1:$port/jobs/$id/bundle"
    document=$(unzip -p "$zip" documento.md | awk 'NR > 1 && /^---$/ { exit } NR > 1')
    settings=$(awk '/^conversion_settings:/ { print; on = 1; next } on && /^[^ ]/ { exit } on' <<<"$document")
    settings_sha256=$(sed -n 's/^settings_sha256: "\(.*\)"$/\1/p' <<<"$document")
    entries+=("$(jq -n --arg source "$sample" --arg zip "${zip#"$out"/}" --argjson job "$job" \
        --arg source_sha256 "$(shasum -a 256 "$sample" | cut -d' ' -f1)" \
        --arg zip_sha256 "$(shasum -a 256 "$zip" | cut -d' ' -f1)" \
        --arg settings "$settings" --arg settings_sha256 "$settings_sha256" \
        '{source: $source, source_sha256: $source_sha256, bundle: $zip, bundle_sha256: $zip_sha256,
          status: $job.status, converter_version: $job.converter_version,
          converter_commit: $job.converter_commit, profile_version: $job.profile_version,
          conversion_id: $job.conversion_id, settings_sha256: $settings_sha256,
          conversion_settings_yaml: $settings}')")
    echo "$sample: $status"
done
printf '%s\n' "${entries[@]}" | jq -s --arg image "$image" \
    --arg image_id "$(docker image inspect -f '{{.Id}}' "$image")" \
    '{image: $image, image_id: $image_id, bundles: .}' > "$out/manifest.json"
echo "corpus: ${#samples[@]} ZIP y manifest.json en $out"
