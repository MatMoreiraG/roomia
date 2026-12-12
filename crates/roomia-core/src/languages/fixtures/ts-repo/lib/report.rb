# Prints a report.
require_relative "format"

class Report
  def render
    Format.call
  end
end
