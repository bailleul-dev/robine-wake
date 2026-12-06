defmodule RobineWakeDemoWeb.JsonLog do
  @moduledoc """
  Logger formatter of the demo under `LOG_FORMAT=json`: one JSON object per
  line. Lines written while serving a request carry its `trace_id` and
  `span_id`, which OpenTelemetry keeps in the logger metadata.

  No field may be named `status`, `host` or `service`: the log collector would
  read it as the line's own. Only the metadata listed here is written.
  """

  @request_fields [:"http.method", :"http.route", :"http.status_code", :duration_ms]

  @doc "The `:logger` formatter callback."
  def format(%{level: level, meta: meta} = event, _config) do
    {Logger.Formatter, text} = Logger.Formatter.new(format: "$message", colors: [enabled: false])

    message =
      event
      |> Logger.Formatter.format(text)
      |> IO.chardata_to_string()
      |> String.replace_invalid()

    line =
      meta
      |> Map.take(@request_fields)
      |> Map.merge(%{timestamp: timestamp(meta), level: level, message: message})
      |> put_id(:trace_id, meta[:otel_trace_id])
      |> put_id(:span_id, meta[:otel_span_id])

    [Jason.encode_to_iodata!(line), ?\n]
  end

  defp timestamp(%{time: microseconds}),
    do: microseconds |> DateTime.from_unix!(:microsecond) |> DateTime.to_iso8601()

  defp put_id(line, _key, nil), do: line
  defp put_id(line, key, id), do: Map.put(line, key, to_string(id))
end
