class User < ApplicationRecord
  self.ignored_columns = ["nickname"]
  NOTE = <<~TEXT
    nickname is in ignored_columns
  TEXT
end
