-- One public ingress slug per instance (`POST /v1/ingress` creates it once).
CREATE UNIQUE INDEX routes_one_ingress ON routes (instance_id) WHERE kind = 'ingress';
