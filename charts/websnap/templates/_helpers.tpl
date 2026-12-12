{{- define "websnap.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "websnap.fullname" -}}
{{- if .Values.fullnameOverride }}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" }}
{{- else if contains (include "websnap.name" .) .Release.Name }}
{{- .Release.Name | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- printf "%s-%s" .Release.Name (include "websnap.name" .) | trunc 63 | trimSuffix "-" }}
{{- end }}
{{- end }}

{{- define "websnap.selectorLabels" -}}
app.kubernetes.io/name: {{ include "websnap.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{- define "websnap.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" }}
{{ include "websnap.selectorLabels" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{- define "websnap.image" -}}
{{ .Values.websnap.image.repository }}:{{ .Values.websnap.image.tag | default .Chart.AppVersion }}
{{- end }}

{{/* Arguments of `websnap sync`, without --every. Validated here so that a
     bad configuration fails at install time, not in a crash-looping pod. */}}
{{- define "websnap.syncArgs" -}}
{{- $s := .Values.source -}}
{{- if not $s.location }}
{{- fail "source.location is required: s3://, gs://, azure:// or https://.../refs/NAME.snap.json" }}
{{- end }}
{{- if and .Values.trust.requireSignature (not .Values.trust.keys) }}
{{- fail "trust.keys is empty while trust.requireSignature is true: add the public key releases are signed with, or set trust.requireSignature=false" }}
{{- end }}
- sync
- {{ $s.location | quote }}
{{- if not (hasPrefix "http" $s.location) }}
- {{ required "source.ref is required for bucket locations" $s.ref | quote }}
{{- else if and $s.ref (regexMatch "^(b3:)?[0-9a-f]{8,64}$" $s.ref) }}
- {{ $s.ref | quote }}
{{- end }}
- --root
- {{ .Values.mountPath | quote }}
- --keep-releases
- {{ .Values.keepReleases | quote }}
{{- range .Values.trust.keys }}
- --trusted-key
- {{ . | quote }}
{{- end }}
{{- if .Values.trust.requireSignature }}
- --require-signature
{{- end }}
{{- if $s.allowHttp }}
- --allow-http
{{- end }}
{{- end }}

{{- define "websnap.syncEnv" -}}
{{- with .Values.source.credentialsSecret }}
envFrom:
  - secretRef:
      name: {{ . }}
{{- end }}
{{- with .Values.source.env }}
env:
  {{- range $k, $v := . }}
  - name: {{ $k }}
    value: {{ $v | quote }}
  {{- end }}
{{- end }}
{{- end }}
