- The F8 foreign CPU quiet check now fails a receipt whose record holds a missing,
  non-finite or negative time or CPU value. A NaN made the coverage and window
  comparisons false, so a malformed record could pass as quiet.
