# The conformance Postgres image on a shifted clock (README "Recording on another date").
FROM pgvector/pgvector:pg16
ARG SHIFT_SECONDS=-7200
RUN apt-get update && apt-get install -y --no-install-recommends libfaketime && rm -rf /var/lib/apt/lists/*
COPY ft-entry.sh /usr/local/bin/ft-entry.sh
RUN chmod +x /usr/local/bin/ft-entry.sh
ENV FAKETIME=${SHIFT_SECONDS} FAKETIME_DONT_FAKE_MONOTONIC=1
ENTRYPOINT ["ft-entry.sh"]
CMD ["postgres"]
